// Traffic of the Chromium build in real Chromium. See shared.ts for the phases.
import { chromium, expect } from '@playwright/test';
import path from 'node:path';

import { closeExtensionTabs, countInHistory, measureTraffic, PASSPHRASE } from './shared';

const extensionPath = path.resolve(import.meta.dirname, '../../.output/chrome-mv3-e2e');

measureTraffic('chromium', async () => {
  const context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
  });
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const extensionUrl = `chrome-extension://${new URL(worker.url()).host}`;
  const openExtensionPage = async (file: string) => {
    const page = await context.newPage();
    await page.goto(`${extensionUrl}/${file}`);
    return page;
  };

  return {
    async signUp(server, login) {
      const options = await openExtensionPage('options.html');
      await options.getByRole('tab', { name: 'Create account' }).click();
      await options.getByLabel('Server').fill(server);
      await options.getByLabel('Login (email or username)').fill(login);
      await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
      await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
      await options.getByLabel('Name for this device').fill('Traffic Chromium');
      await options.getByRole('button', { name: 'Create account' }).click();
      await options.getByRole('button', { name: 'I saved it' }).click({ timeout: 30_000 });
      await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
      for (const name of ['Open tabs', 'History (last 90 days)', 'Bookmarks']) await options.getByLabel(name).check();
    },
    async openTab(url) {
      const page = await context.newPage();
      await page.goto(url);
      return page;
    },
    async closeExtensionPages() {
      const page = await openExtensionPage('popup.html');
      const left = await page.evaluate(closeExtensionTabs);
      await expect.poll(() => context.pages().filter((p) => !p.url().startsWith('http')).length).toBe(0);
      return left;
    },
    async countInHistory(urls) {
      const page = await openExtensionPage('popup.html');
      return page.evaluate(countInHistory, urls);
    },
    close: () => context.close(),
  };
});
