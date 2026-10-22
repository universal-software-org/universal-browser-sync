import { chromium, expect, test, type BrowserContext } from '@playwright/test';
import path from 'node:path';

const extensionPath = path.resolve(import.meta.dirname, '../.output/chrome-mv3-e2e');

let context: BrowserContext | undefined;

test.beforeAll(async () => {
  context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
  });
});

test.afterAll(() => context?.close());

test('popup talks to the MV3 service worker and shows the signed-out state', async () => {
  if (!context) throw new Error('browser failed to launch');
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const extensionId = new URL(worker.url()).host;

  const page = await context.newPage();
  await page.goto(`chrome-extension://${extensionId}/popup.html`);
  await expect(page.getByRole('button', { name: 'Sign in or create account' })).toBeVisible();
});

test('options page renders the sign-in form', async () => {
  if (!context) throw new Error('browser failed to launch');
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const options = await context.newPage();
  await options.goto(`chrome-extension://${new URL(worker.url()).host}/options.html`);
  await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible();
});
