// Traffic of the Firefox build in real Firefox, driven with Puppeteer as e2e/firefox.spec.ts
// does. See shared.ts for the phases.
import { expect } from '@playwright/test';
import path from 'node:path';
import puppeteer, { type ElementHandle, type Page } from 'puppeteer';

import { closeExtensionTabs, countInHistory, measureTraffic, PASSPHRASE } from './shared';

const extensionPath = path.resolve(import.meta.dirname, '../../.output/firefox-mv3-e2e');
const ADDON_ID = 'sync@universal-browser-sync';
/** Firefox picks a random origin per install; this pins it. */
const EXTENSION_UUID = '6f1d2c3b-4a5e-4f60-8a7b-9c0d1e2f3a4b';
const extensionUrl = `moz-extension://${EXTENSION_UUID}`;

/** Types into the input labelled `label`. */
async function fill(page: Page, label: string, value: string): Promise<void> {
  const input = await page.evaluateHandle((label) => {
    const match = [...document.querySelectorAll('label')].find((l) => l.textContent!.trim().startsWith(label));
    return (match?.control ?? match?.querySelector('input')) as HTMLInputElement;
  }, label);
  await input.evaluate((el) => el.select());
  await input.type(value);
}

async function click(page: Page, selector: string, text: string): Promise<void> {
  const found = await page.waitForSelector(`${selector} ::-p-text(${text})`);
  await found!.click();
}

/** Checks the box labelled `label` and waits for the setting to save. */
async function check(page: Page, label: string): Promise<void> {
  const box = (await page.waitForFunction(
    (label) => {
      const match = [...document.querySelectorAll('label')].find((l) => l.textContent!.trim().startsWith(label));
      return (match?.control ?? match?.querySelector('input')) as HTMLInputElement | null;
    },
    {},
    label,
  )) as ElementHandle<HTMLInputElement>;
  await box.click();
  await expect.poll(() => box.evaluate((el) => el.checked)).toBe(true);
}

measureTraffic('firefox', async () => {
  const browser = await puppeteer.launch({
    browser: 'firefox',
    args: ['-remote-allow-system-access'],
    extraPrefsFirefox: { 'extensions.webextensions.uuids': JSON.stringify({ [ADDON_ID]: EXTENSION_UUID }) },
  });
  await browser.installExtension(extensionPath);

  // Firefox never reports an extension page's load to Puppeteer, so wait for the document.
  const openExtensionPage = async (file: string) => {
    const page = await browser.newPage();
    const url = `${extensionUrl}/${file}`;
    await page.goto(url, { timeout: 1_000 }).catch(() => {});
    await expect
      .poll(() => page.evaluate(() => (document.readyState === 'complete' ? location.href : null)).catch(() => null))
      .toBe(url);
    return page;
  };

  return {
    async signUp(server, login) {
      const options = await openExtensionPage('options.html');
      await click(options, '[role=tab]', 'Create account');
      await fill(options, 'Server', server);
      await fill(options, 'Login (email or username)', login);
      await fill(options, 'Passphrase', PASSPHRASE);
      await fill(options, 'Confirm passphrase', PASSPHRASE);
      await fill(options, 'Name for this device', 'Traffic Firefox');
      await options.waitForSelector('::-p-text(Server reachable.)');
      await click(options, 'button[type=submit]', 'Create account');
      await options.waitForSelector('.recovery', { timeout: 30_000 });
      await click(options, 'button', 'I saved it');
      await options.waitForSelector(`::-p-text(Signed in as ${login})`);
      for (const name of ['Open tabs', 'History', 'Bookmarks']) await check(options, name);
    },
    async openTab(url) {
      const page = await browser.newPage();
      await page.goto(url);
      return page;
    },
    async closeExtensionPages() {
      const page = await openExtensionPage('popup.html');
      return page.evaluate(closeExtensionTabs);
    },
    async countInHistory(urls) {
      const page = await openExtensionPage('popup.html');
      return page.evaluate(countInHistory, urls);
    },
    close: () => browser.close(),
  };
});
