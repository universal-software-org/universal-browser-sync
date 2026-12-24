import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: 'e2e',
  // The store screenshots run on their own: `npm run store:screenshots`.
  // The traffic measurement too: `npm run traffic`.
  testIgnore: [
    ...(process.env.UBS_STORE_SHOTS ? [] : ['store/**']),
    ...(process.env.UBS_TRAFFIC ? [] : ['traffic/**']),
  ],
  // Its own folder, so a run doesn't clear the measurements in test-results/traffic.
  outputDir: process.env.UBS_TRAFFIC ? 'test-results/traffic-artifacts' : 'test-results',
  globalSetup: './e2e/global-setup.ts',
  timeout: 60_000,
  // Tests share one dev server but each uses its own browser profile and account.
  workers: 1,
});
