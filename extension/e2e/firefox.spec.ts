// The Firefox build in real Firefox, against the real server and the Rust `ubs` CLI
// as a second device. Playwright can't load an extension into Firefox, so this spec
// drives Firefox with Puppeteer over WebDriver BiDi, still under Playwright's runner
// and dev server. Install the browser with `npx puppeteer browsers install firefox`.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import puppeteer, { type Browser, type Page } from 'puppeteer';

import { repoRoot } from '../tests/dev-server';

/** The extension API inside `page.evaluate` on an extension page. */
declare const chrome: {
  runtime: { sendMessage(message: unknown): Promise<unknown> };
  bookmarks: {
    search(query: { url: string }): Promise<Array<{ id: string; parentId?: string }>>;
    create(details: { parentId: string; title: string; url: string }): Promise<{ id: string }>;
  };
};

const extensionPath = path.resolve(import.meta.dirname, '../.output/firefox-mv3-e2e');
const ADDON_ID = 'sync@universal-browser-sync';
/** Firefox picks a random origin per install; this pins it. */
const EXTENSION_UUID = '6f1d2c3b-4a5e-4f60-8a7b-9c0d1e2f3a4b';
const extensionUrl = `moz-extension://${EXTENSION_UUID}`;
const PASSPHRASE = 'correct horse battery staple';

function ubs(sessionFile: string, ...args: string[]): string {
  return execFileSync(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: sessionFile, UBS_PASSPHRASE: PASSPHRASE },
    encoding: 'utf8',
  });
}

/**
 * Opens an extension page. Firefox navigates there but never reports the load to
 * Puppeteer, so the navigation is given up on and the document waited for instead.
 */
async function openExtensionPage(browser: Browser, file: string): Promise<Page> {
  const page = await browser.newPage();
  const url = `${extensionUrl}/${file}`;
  await page.goto(url, { timeout: 1_000 }).catch(() => {});
  await expect
    .poll(() => page.evaluate(() => (document.readyState === 'complete' ? location.href : null)).catch(() => null))
    .toBe(url);
  return page;
}

// Puppeteer's ARIA queries don't reach extension pages, so these find controls by their text.

/** Types into the input labelled `label` (the label's text starts with it), replacing its value. */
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

/** Checks the box labelled `label`, waiting for its setting to save as Playwright's `check()` does. */
async function check(page: Page, label: string): Promise<void> {
  const box = await page.evaluateHandle((label) => {
    const match = [...document.querySelectorAll('label')].find((l) => l.textContent!.trim().startsWith(label));
    return (match?.control ?? match?.querySelector('input')) as HTMLInputElement;
  }, label);
  await box.click();
  await expect.poll(() => box.evaluate((el) => el.checked)).toBe(true);
}

let browser: Browser;

test.beforeEach(async () => {
  browser = await puppeteer.launch({
    browser: 'firefox',
    // WebDriver BiDi only reaches moz-extension pages with system access.
    args: ['-remote-allow-system-access'],
    extraPrefsFirefox: { 'extensions.webextensions.uuids': JSON.stringify({ [ADDON_ID]: EXTENSION_UUID }) },
  });
  await browser.installExtension(extensionPath);
});

test.afterEach(() => browser?.close());

test('the Firefox build signs up and syncs tabs and bookmarks with a CLI device', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-${Date.now()}@example.com`;

  // 1. Create the account in the options page.
  const options = await openExtensionPage(browser, 'options.html');
  await click(options, '[role=tab]', 'Create account');
  await fill(options, 'Server', server);
  await fill(options, 'Login (email or username)', login);
  await fill(options, 'Passphrase', PASSPHRASE);
  await fill(options, 'Confirm passphrase', PASSPHRASE);
  await fill(options, 'Name for this device', 'E2E Firefox');
  await click(options, 'button[type=submit]', 'Create account');
  await options.waitForSelector('.recovery', { timeout: 30_000 });
  expect(await options.$eval('.recovery', (el) => el.textContent)).toMatch(/^([A-Z2-7]{4}-){13}[A-Z2-7]{4}$/);
  await click(options, 'button', 'I saved it');
  await options.waitForSelector(`::-p-text(Signed in as ${login})`);
  for (const name of ['Open tabs', 'Bookmarks']) await check(options, name);

  // 2. The CLI signs in and bookmarks into the toolbar and the Bookmarks Menu.
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const put = (guid: string, record: object) =>
    ubs(session, 'put', 'bookmarks', guid, JSON.stringify(record), '--raw-id');
  put('cliToolbar01', {
    type: 'bookmark',
    parentId: 'toolbar',
    title: 'From the CLI',
    url: 'https://example.org/cli-bar',
  });
  put('cliMenu00001', {
    type: 'bookmark',
    parentId: 'menu',
    title: 'In the menu',
    url: 'https://example.org/cli-menu',
  });

  // 3. Firefox bookmarks something in its own toolbar.
  await options.evaluate(() =>
    chrome.bookmarks.create({
      parentId: 'toolbar_____',
      title: 'From Firefox',
      url: 'https://example.org/from-firefox',
    }),
  );

  // 4. Both land where they belong: Firefox has a real Bookmarks Menu, unlike Chrome.
  const parentOf = (url: string) =>
    options.evaluate(async (u) => (await chrome.bookmarks.search({ url: u }))[0]?.parentId ?? null, url);
  await expect
    .poll(
      async () => {
        await options.evaluate(() => chrome.runtime.sendMessage({ type: 'syncNow' }));
        return parentOf('https://example.org/cli-bar');
      },
      { timeout: 20_000 },
    )
    .toBe('toolbar_____');
  expect(await parentOf('https://example.org/cli-menu')).toBe('menu________');
  await expect
    .poll(() => ubs(session, 'get', 'bookmarks'), { timeout: 20_000 })
    .toContain('https://example.org/from-firefox');

  // 5. The CLI decrypts Firefox's open tabs, which name the browser.
  await expect.poll(() => ubs(session, 'get', 'tabs'), { timeout: 20_000 }).toContain('E2E Firefox');
  expect(ubs(session, 'get', 'tabs')).toContain('"browser":"firefox"');
});
