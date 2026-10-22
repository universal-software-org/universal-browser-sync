// Full flow in real Chromium: create an account through the options page, then
// exchange tabs with a second device played by the Rust `ubs` CLI. This checks
// that the browser's WASM crypto, running under the extension CSP, interoperates
// with the native client through the real server.
import { type BrowserContext, chromium, expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

import { repoRoot } from '../tests/dev-server';

/** The extension API inside `page.evaluate` on an extension page. */
declare const chrome: {
  runtime: { sendMessage(message: unknown): Promise<unknown> };
  history: { search(query: { text: string; startTime?: number }): Promise<Array<{ url?: string }>> };
  bookmarks: {
    search(query: { url: string }): Promise<Array<{ id: string; parentId?: string; title: string }>>;
    get(id: string): Promise<Array<{ id: string; parentId?: string; title: string; folderType?: string }>>;
    create(details: { parentId: string; title: string; url: string }): Promise<{ id: string }>;
  };
};

const extensionPath = path.resolve(import.meta.dirname, '../.output/chrome-mv3-e2e');
const PASSPHRASE = 'correct horse battery staple';

function ubs(sessionFile: string, ...args: string[]): string {
  return execFileSync(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: sessionFile, UBS_PASSPHRASE: PASSPHRASE },
    encoding: 'utf8',
  });
}

let context: BrowserContext;

/** Creates an account through the options page; returns the extension origin. */
async function signUpInBrowser(server: string, login: string): Promise<string> {
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const extensionUrl = `chrome-extension://${new URL(worker.url()).host}`;
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByRole('button', { name: 'Create a new account' }).click();
  await options.getByLabel('Server').fill(server);
  await options.getByLabel('Login (email or username)').fill(login);
  await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
  await options.getByLabel('Name for this device').fill('E2E Chromium');
  await options.getByRole('button', { name: 'Create account' }).click();
  await expect(options.locator('.recovery')).toHaveText(/^([A-Z2-7]{4}-){12}[A-Z2-7]{4}$/, { timeout: 30_000 });
  await options.getByRole('button', { name: 'I saved it' }).click();
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  await options.close();
  return extensionUrl;
}

// A fresh browser profile per test: each signs in to its own account.
test.beforeEach(async () => {
  context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
  });
});

test.afterEach(() => context?.close());

test('sign up in the browser and exchange tabs with a CLI device', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-${Date.now()}@example.com`;
  // 1. Create the account in the options page (WASM Argon2id + key wrapping in the service worker).
  const extensionUrl = await signUpInBrowser(server, login);

  // 2. A second device signs in natively with the same passphrase and publishes its tabs.
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const cliDevice = ubs(session, 'device-id').trim();
  const cliTabs = {
    deviceId: cliDevice,
    deviceName: 'CLI laptop',
    browser: 'other',
    updated: Date.now(),
    windows: [[{ url: 'https://example.org/from-cli', title: 'From the CLI', pinned: false }]],
  };
  ubs(session, 'put', 'tabs', cliDevice, JSON.stringify(cliTabs), '--raw-id');

  // 3. The browser has a web page open; syncing uploads it and downloads the CLI's tabs.
  const page = await context.newPage();
  const openUrl = `${server}/v1/collections?opened-in-browser`;
  await page.goto(openUrl);

  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.getByRole('button', { name: 'Sync now' }).click();
  await expect(popup.getByText('Synced just now')).toBeVisible();
  await expect(popup.getByRole('heading', { name: /^CLI laptop/ })).toBeVisible();
  await expect(popup.getByRole('link', { name: 'From the CLI' })).toHaveAttribute('href', 'https://example.org/from-cli');

  // 4. The CLI decrypts the browser's snapshot.
  const pulled = ubs(session, 'get', 'tabs');
  expect(pulled).toContain(openUrl);
  expect(pulled).toContain('E2E Chromium');

  // 5. Send tab, CLI -> browser: delivered over the push channel, the browser
  //    opens it without any manual sync.
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Chromium'))!
    .trim()
    .split(/\s+/)[0]!;
  const sentUrl = `${server}/v1/collections?sent-from-cli`;
  const opened = context.waitForEvent('page', { predicate: (p) => p.url() === sentUrl, timeout: 15_000 });
  ubs(session, 'send-tab', browserDevice, sentUrl, '--title', 'Sent from the CLI');
  await opened;

  // 6. Send tab, browser -> CLI, through the background's sendTab handler (the
  //    popup buttons send this message; they hide themselves here because the
  //    popup, opened as a tab, is the active tab).
  const reply = await popup.evaluate(
    ([deviceId, url]) => chrome.runtime.sendMessage({ type: 'sendTab', deviceId, url, title: 'From the browser' }),
    [cliDevice, 'https://example.org/from-browser'] as const,
  );
  expect(reply).toEqual({ ok: true, value: {} });
  const inbox = ubs(session, 'commands', '--ack');
  expect(inbox).toContain('E2E Chromium\thttps://example.org/from-browser\tFrom the browser');
  expect(ubs(session, 'commands')).toBe(''); // acknowledged
});

test('history syncs both ways between Chromium and a CLI device', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-history-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  // CLI -> browser: a visit from another device lands in Chromium's history.
  const remoteUrl = 'https://example.org/visited-on-the-cli';
  const record = { url: remoteUrl, title: 'Visited on the CLI', visits: [Date.now() - 60_000] };
  ubs(session, 'put', 'history', remoteUrl, JSON.stringify(record));

  // Browser -> CLI: a page visited in Chromium.
  const visitedUrl = `${server}/v1/collections?visited-in-browser`;
  const page = await context.newPage();
  await page.goto(visitedUrl);

  const ext = await context.newPage();
  await ext.goto(`${extensionUrl}/popup.html`);
  await expect
    .poll(
      async () => {
        await ext.evaluate(() => chrome.runtime.sendMessage({ type: 'syncNow' }));
        return ext.evaluate(async (url) => (await chrome.history.search({ text: url, startTime: 0 })).length, remoteUrl);
      },
      { timeout: 20_000 },
    )
    .toBeGreaterThan(0);
  await expect.poll(() => ubs(session, 'get', 'history'), { timeout: 20_000 }).toContain(visitedUrl);
});

test('bookmarks sync both ways between Chromium and a CLI device', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-bookmarks-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  // CLI -> browser: one bookmark for the toolbar, one for Firefox's Bookmarks Menu.
  const put = (guid: string, record: object) => ubs(session, 'put', 'bookmarks', guid, JSON.stringify(record), '--raw-id');
  put('cliToolbar01', { type: 'bookmark', parentId: 'toolbar', title: 'From the CLI', url: 'https://example.org/cli-bar' });
  put('cliMenu00001', { type: 'bookmark', parentId: 'menu', title: 'In the menu', url: 'https://example.org/cli-menu' });

  // Browser -> CLI: a bookmark made in Chromium's bookmarks bar.
  const ext = await context.newPage();
  await ext.goto(`${extensionUrl}/popup.html`);
  await ext.evaluate(() =>
    chrome.bookmarks.create({ parentId: '1', title: 'From Chromium', url: 'https://example.org/from-chromium' }),
  );

  const parentOf = (url: string) =>
    ext.evaluate(async (u) => {
      const [hit] = await chrome.bookmarks.search({ url: u });
      if (!hit?.parentId) return null;
      const [parent] = await chrome.bookmarks.get(hit.parentId);
      return { title: parent!.title, folderType: parent!.folderType ?? null, id: parent!.id };
    }, url);

  await expect
    .poll(
      async () => {
        await ext.evaluate(() => chrome.runtime.sendMessage({ type: 'syncNow' }));
        return parentOf('https://example.org/cli-bar');
      },
      { timeout: 20_000 },
    )
    .toMatchObject({ id: '1' });
  // Chrome has no Bookmarks Menu; it becomes a folder of that name.
  expect(await parentOf('https://example.org/cli-menu')).toMatchObject({ title: 'Bookmarks Menu' });
  await expect.poll(() => ubs(session, 'get', 'bookmarks'), { timeout: 20_000 }).toContain('https://example.org/from-chromium');
});
