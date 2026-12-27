// Full flow in real Chromium: create an account through the options page, then
// exchange tabs with a second device played by the Rust `ubs` CLI. This checks
// that the browser's WASM crypto, running under the extension CSP, interoperates
// with the native client through the real server.
import { type BrowserContext, chromium, expect, test } from '@playwright/test';
import { type ChildProcessWithoutNullStreams, execFileSync, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { type AddressInfo, type Socket, createConnection, createServer as createTcpServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';

import qrcode from 'qrcode-generator';

import { DEV_ADMIN_TOKEN, repoRoot, startDevServer } from '../tests/dev-server';
import { peakMemory, residentMiB, sha256 } from './measure';

/** The extension API inside `page.evaluate` on an extension page. */
declare const chrome: {
  runtime: {
    sendMessage(message: unknown): Promise<unknown>;
    connect(info: { name: string }): {
      postMessage(message: unknown): void;
      onMessage: { addListener(listener: (message: unknown) => void): void };
    };
  };
  history: { search(query: { text: string; startTime?: number }): Promise<Array<{ url?: string }>> };
  bookmarks: {
    search(query: { url: string }): Promise<Array<{ id: string; parentId?: string; title: string }>>;
    get(id: string): Promise<Array<{ id: string; parentId?: string; title: string; folderType?: string }>>;
    create(details: { parentId: string; title: string; url: string }): Promise<{ id: string }>;
  };
  downloads: {
    search(query: { state?: string }): Promise<Array<{ filename: string; fileSize: number }>>;
  };
  tabs: { query(query: { active: boolean }): Promise<Array<{ url?: string }>> };
  notifications: { getAll(callback: (all: Record<string, unknown>) => void): void };
};

const extensionPath = path.resolve(import.meta.dirname, '../.output/chrome-mv3-e2e');
const PASSPHRASE = 'correct horse battery staple';
/** What Chromium's fake camera shows; a test writes a QR code here before scanning. */
const fakeCamera = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-camera-')), 'camera.y4m');

/** Writes `text` as a QR code, black on white, in the YUV4MPEG2 format the fake camera reads. */
function showOnCamera(text: string): void {
  const qr = qrcode(0, 'M');
  qr.addData(text);
  qr.make();
  const modules = qr.getModuleCount();
  const scale = 8;
  const side = 480; // even, as 4:2:0 chroma needs
  const offset = Math.floor((side - modules * scale) / 2);
  const luma = Buffer.alloc(side * side, 255);
  for (let y = 0; y < modules * scale; y++) {
    for (let x = 0; x < modules * scale; x++) {
      if (qr.isDark(Math.floor(y / scale), Math.floor(x / scale))) luma[(y + offset) * side + x + offset] = 0;
    }
  }
  const chroma = Buffer.alloc((side / 2) * (side / 2) * 2, 128);
  const frame = Buffer.concat([Buffer.from('FRAME\n'), luma, chroma]);
  writeFileSync(
    fakeCamera,
    Buffer.concat([Buffer.from(`YUV4MPEG2 W${side} H${side} F30:1 Ip A1:1 C420jpeg\n`), frame, frame]),
  );
}

function ubs(sessionFile: string, ...args: string[]): string {
  return execFileSync(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: sessionFile, UBS_PASSPHRASE: PASSPHRASE },
    encoding: 'utf8',
  });
}

let context: BrowserContext;

/** Runs `ubs` in the background, collecting its stdout so tests can wait for lines. */
function ubsLive(sessionFile: string, ...args: string[]) {
  const child: ChildProcessWithoutNullStreams = spawn(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: sessionFile, UBS_PASSPHRASE: PASSPHRASE },
  });
  let out = '';
  child.stdout.on('data', (d: Buffer) => (out += d.toString()));
  child.stderr.on('data', (d: Buffer) => (out += d.toString()));
  const exited = new Promise<number | null>((resolve) => child.on('exit', resolve));
  return {
    child,
    exited,
    /** Resolves with the first capture group of `pattern` once it appears in the output. */
    async waitFor(pattern: RegExp, timeout = 20_000): Promise<string> {
      const deadline = Date.now() + timeout;
      for (;;) {
        const m = pattern.exec(out);
        if (m) return m[1] ?? m[0];
        if (Date.now() > deadline) throw new Error(`timed out waiting for ${pattern}; output:\n${out}`);
        await new Promise((r) => setTimeout(r, 100));
      }
    },
  };
}

/** Creates an account through the options page; returns the extension origin. */
async function signUpInBrowser(server: string, login: string): Promise<string> {
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const extensionUrl = `chrome-extension://${new URL(worker.url()).host}`;
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByRole('tab', { name: 'Create account' }).click();
  await options.getByLabel('Server').fill(server);
  await options.getByLabel('Login (email or username)').fill(login);
  await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
  await options.getByLabel('Name for this device').fill('E2E Chromium');
  await options.getByRole('button', { name: 'Create account' }).click();
  await expect(options.locator('.recovery')).toHaveText(/^([A-Z2-7]{4}-){13}[A-Z2-7]{4}$/, { timeout: 30_000 });
  await options.getByRole('button', { name: 'I saved it' }).click();
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  // A new device syncs nothing until the user opts in.
  for (const name of ['Open tabs', 'History (last 90 days)', 'Bookmarks']) {
    await expect(options.getByLabel(name)).not.toBeChecked();
    await options.getByLabel(name).check();
  }
  await options.close();
  return extensionUrl;
}

// A fresh browser profile per test: each signs in to its own account.
test.beforeEach(async () => {
  context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    args: [
      `--disable-extensions-except=${extensionPath}`,
      `--load-extension=${extensionPath}`,
      // A camera that shows whatever showOnCamera() last wrote, allowed without a prompt.
      '--use-fake-ui-for-media-stream',
      '--use-fake-device-for-media-stream',
      `--use-file-for-fake-video-capture=${fakeCamera}`,
    ],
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

  // 3. The browser has a web page open; syncing uploads it, and Open tabs fetches the CLI's tabs.
  const page = await context.newPage();
  const openUrl = `${server}/v1/collections?opened-in-browser`;
  await page.goto(openUrl);

  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.getByRole('button', { name: 'Sync now' }).click();
  await expect(popup.getByText('Synced just now')).toBeVisible();
  // Listed under the name the device registered, not the one in its snapshot.
  await expect(popup.locator('summary', { hasText: /^ubs-cli on / })).toBeVisible();
  await expect(popup.locator('summary', { hasText: /^CLI laptop/ })).toHaveCount(0);
  await expect(popup.getByRole('link', { name: 'From the CLI' })).toHaveAttribute(
    'href',
    'https://example.org/from-cli',
  );
  // The settings page's Open tabs view lists them the same way.
  const settings = await context.newPage();
  await settings.goto(`${extensionUrl}/options.html#tabs`);
  await expect(settings.locator('summary', { hasText: /^ubs-cli on / })).toBeVisible();
  await expect(settings.getByRole('link', { name: 'From the CLI' })).toBeVisible();
  await settings.close();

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
  // The browser told the CLI it opened the tab the CLI sent.
  await expect.poll(() => ubs(session, 'commands'), { timeout: 10_000 }).toMatch(/E2E Chromium\treceipt\t\S+\topened/);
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
        return ext.evaluate(
          async (url) => (await chrome.history.search({ text: url, startTime: 0 })).length,
          remoteUrl,
        );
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
  await expect
    .poll(() => ubs(session, 'get', 'bookmarks'), { timeout: 20_000 })
    .toContain('https://example.org/from-chromium');
});

test('the options page shows the account bookmarks and history', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-browse-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  const put = (guid: string, record: object) =>
    ubs(session, 'put', 'bookmarks', guid, JSON.stringify(record), '--raw-id');
  put('cliFolder001', { type: 'folder', parentId: 'toolbar', title: 'Reading', children: ['cliInner0001'] });
  put('cliInner0001', { type: 'bookmark', parentId: 'cliFolder001', title: 'Inner', url: 'https://example.org/inner' });
  // More than one page of history; the last one written is the newest.
  const pages = 120;
  for (let i = 0; i < pages; i++) {
    const url = `https://example.org/page-${i}`;
    ubs(
      session,
      'put',
      'history',
      url,
      JSON.stringify({ url, title: `Page ${i}`, visits: [Date.now() - (pages - i) * 60_000] }),
    );
  }

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html#bookmarks`);
  await expect(options.getByRole('tab', { name: 'Bookmarks' })).toHaveAttribute('aria-selected', 'true');
  await expect(options.getByText('Bookmarks toolbar')).toBeVisible();
  await options.getByText('Reading').click();
  await expect(options.getByRole('link', { name: 'Inner' })).toBeVisible();

  await options.getByRole('tab', { name: 'History' }).click();
  const rows = options.locator('.history li');
  await expect(rows.first()).toContainText(`Page ${pages - 1}`);
  await expect(rows).toHaveCount(100);
  // Scrolling to the end loads the next page.
  await rows.last().scrollIntoViewIfNeeded();
  await expect(rows).toHaveCount(pages);
  await expect(rows.last()).toContainText('Page 0');

  // The tab order (Shared joins once the device list, with the CLI, has loaded), and open
  // tabs shown as in the popup (none from other devices here).
  // Three tabs while there is no other device to share with, then the views under Browse.
  await expect(options.getByRole('tab')).toContainText(['Sync', 'Browse', 'Account', 'Open tabs']);
  await options.getByRole('tab', { name: 'Open tabs' }).click();
  await expect(options.getByText('No other devices have synced tabs yet.')).toBeVisible();

  // The popup has the same view-only tabs, minus Options, and reopens on the one left open.
  let popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await expect(popup.getByRole('tab')).toContainText(['Open tabs', 'History', 'Bookmarks']);
  await popup.getByRole('tab', { name: 'History' }).click();
  await expect(popup.locator('.history li').first()).toContainText(`Page ${pages - 1}`);
  await expect(popup.getByText(/^View only · loaded/).filter({ visible: true })).toBeVisible();
  await popup.close();
  popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await expect(popup.getByRole('tab', { name: 'History' })).toHaveAttribute('aria-selected', 'true');
});

test('the storage line updates after a sync, without a reload', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-usage-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByRole('tab', { name: 'Account' }).click();
  const usage = options.getByText(/^Storage: \d+ KiB of \d+ (MiB|GiB) used$/);
  await expect(usage).toBeVisible({ timeout: 15_000 });
  const shown = async () => Number((await usage.textContent())!.match(/\d+/)![0]);
  const before = await shown();
  const visibility = (state: string) =>
    options.evaluate((state) => {
      Object.defineProperty(document, 'visibilityState', { value: state, configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
    }, state);

  // A settings tab nobody is looking at doesn't ask.
  await visibility('hidden');
  // Another device uploads ~20 KiB (random, so it doesn't compress); the push makes this one
  // sync, and the line follows.
  const title = randomBytes(15_000).toString('base64');
  ubs(
    session,
    'put',
    'bookmarks',
    'cliBig000001',
    JSON.stringify({ type: 'bookmark', parentId: 'toolbar', title, url: 'https://example.org/big' }),
    '--raw-id',
  );
  await expect
    .poll(() => options.evaluate(() => chrome.bookmarks.search({ url: 'https://example.org/big' })), {
      timeout: 15_000,
    })
    .toHaveLength(1);
  await options.waitForTimeout(1_000);
  expect(await shown()).toBe(before);
  await visibility('visible');
  await expect.poll(shown, { timeout: 15_000 }).toBeGreaterThanOrEqual(before + 15);
});

test('a collection the account may not grow is shown switched off, and files capped by its storage', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-limits-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const resp = await fetch(`${process.env.UBS_E2E_ADMIN}/admin/v1/accounts/${encodeURIComponent(login)}/limits`, {
    method: 'PUT',
    headers: { authorization: `Bearer ${DEV_ADMIN_TOKEN}`, 'content-type': 'application/json' },
    body: JSON.stringify({ denied_collections: ['history'], quota_bytes: 100 * 1024 * 1024 }),
  });
  expect(resp.status).toBe(204);

  // Opening the settings page fetches the account's usage, and with it the limits.
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  const history = options.getByLabel('History (last 90 days)');
  await expect(history).toBeDisabled({ timeout: 15_000 });
  await expect(history).not.toBeChecked();
  await expect(options.getByText('Not included in this account.')).toBeVisible();
  await expect(options.getByLabel('Bookmarks')).toBeEnabled();
  // Files up to 1 GiB, but only 100 MiB of storage: the storage is what counts.
  await expect(
    options.getByText(/Your other devices can send files up to [\d.]+ MiB here, the storage left on the server\./),
  ).toBeVisible();
});

test('open pages follow along when another device removes this one', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-removed-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Chromium'))!
    .trim()
    .split(/\s+/)[0]!;

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await expect(popup.getByRole('button', { name: 'Sync now' })).toBeVisible();

  // The push channel tells the background at once; both pages switch without a reload.
  ubs(session, 'revoke', browserDevice);
  const notice = /removed from the account on another device/;
  await expect(options.getByText(notice)).toBeVisible({ timeout: 15_000 });
  await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible();
  await expect(popup.getByText(notice)).toBeVisible();
  await expect(popup.getByRole('button', { name: 'Sign in or create account' })).toBeVisible();
});

test('changing the passphrase in the browser: the old one stops working, the new one signs in, and sync carries on', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-passphrase-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const NEW_PASSPHRASE = 'violet harbour tangerine quiet 87';

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  await options.getByRole('tab', { name: 'Account' }).click();
  await options.getByText('Change passphrase', { exact: true }).first().click();
  await options.getByLabel('Current passphrase').fill(PASSPHRASE);
  await options.getByLabel('New passphrase', { exact: true }).fill(NEW_PASSPHRASE);
  await expect(options.getByText('Strong enough.')).toBeVisible();
  await options.getByLabel('Confirm new passphrase').fill(NEW_PASSPHRASE);
  await options.getByRole('button', { name: 'Change passphrase' }).click();
  await expect(options.getByText(/^Passphrase changed\./)).toBeVisible({ timeout: 30_000 });

  // Another device: the old passphrase no longer opens the account, the new one does.
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  expect(() => ubs(session, 'login', '--server', server, '--login', login)).toThrow();
  execFileSync(path.join(repoRoot, 'target/release/ubs'), ['login', '--server', server, '--login', login], {
    env: { ...process.env, UBS_SESSION_FILE: session, UBS_PASSPHRASE: NEW_PASSPHRASE },
    encoding: 'utf8',
  });

  // This browser stays signed in and keeps syncing.
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.getByRole('button', { name: 'Sync now' }).click();
  await expect(popup.getByText('Synced just now')).toBeVisible();
});

test('a browser signed out of its account gets back in with the recovery key and a new passphrase', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-recover-${Date.now()}@example.com`;
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const extensionUrl = `chrome-extension://${new URL(worker.url()).host}`;
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByRole('tab', { name: 'Create account' }).click();
  await options.getByLabel('Server').fill(server);
  await options.getByLabel('Login (email or username)').fill(login);
  await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
  await options.getByLabel('Name for this device').fill('E2E Chromium');
  await options.getByRole('button', { name: 'Create account' }).click();
  await expect(options.locator('.recovery')).toHaveText(/^([A-Z2-7]{4}-){13}[A-Z2-7]{4}$/, { timeout: 30_000 });
  const recoveryKey = (await options.locator('.recovery').textContent())!.trim();
  await options.getByRole('button', { name: 'I saved it' }).click();
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();

  // Another device removes this browser, so it is signed out and has only the recovery key left.
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Chromium'))!
    .trim()
    .split(/\s+/)[0]!;
  ubs(session, 'revoke', browserDevice);
  await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible({ timeout: 15_000 });

  const NEW_PASSPHRASE = 'amber lantern ocean seven 42';
  await options.getByRole('button', { name: 'Use recovery key' }).click();
  await options.getByLabel('Server').fill(server);
  await options.getByLabel('Login (email or username)').fill(login);
  await options.getByLabel('Recovery key').fill(recoveryKey);
  await options.getByLabel('New passphrase', { exact: true }).fill(NEW_PASSPHRASE);
  await options.getByLabel('Confirm new passphrase').fill(NEW_PASSPHRASE);
  await options.getByLabel('Name for this device').fill('E2E Recovered');
  await options.getByRole('button', { name: 'Recover account' }).click();
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible({ timeout: 30_000 });

  // The new passphrase now opens the account from another device; the old one does not.
  const other = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  expect(() => ubs(other, 'login', '--server', server, '--login', login)).toThrow();
  execFileSync(path.join(repoRoot, 'target/release/ubs'), ['login', '--server', server, '--login', login], {
    env: { ...process.env, UBS_SESSION_FILE: other, UBS_PASSPHRASE: NEW_PASSPHRASE },
    encoding: 'utf8',
  });
});

test('after the browser restarts, sync is locked until the passphrase is typed, then carries on', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-restart-${Date.now()}@example.com`;
  await context.close();
  const profile = mkdtempSync(path.join(tmpdir(), 'ubs-e2e-profile-'));
  const launch = () =>
    chromium.launchPersistentContext(profile, {
      channel: 'chromium',
      args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
    });
  context = await launch();
  const extensionUrl = await signUpInBrowser(server, login);
  await context.close();

  // The same profile, started again: the account is still there, but its key is not unlocked.
  context = await launch();
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const reopened = `chrome-extension://${new URL(worker.url()).host}`;
  expect(reopened).toBe(extensionUrl);
  const popup = await context.newPage();
  // A browser that starts with a locked account can open its settings page by itself, which
  // interrupts a first navigation to the popup, so go again until the popup is what loaded.
  await expect(async () => {
    await popup.goto(`${reopened}/popup.html`);
    await expect(popup.getByRole('heading', { name: 'Sync is locked' })).toBeVisible({ timeout: 5_000 });
  }).toPass({ timeout: 30_000 });
  await expect(popup.getByText(login)).toBeVisible();

  await popup.getByLabel('Passphrase').fill('not the passphrase at all');
  await popup.getByRole('button', { name: 'Unlock' }).click();
  await expect(popup.getByRole('alert').filter({ hasText: /./ })).toBeVisible();
  await expect(popup.getByRole('heading', { name: 'Sync is locked' })).toBeVisible();

  await popup.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await popup.getByRole('button', { name: 'Unlock' }).click();
  await expect(popup.getByRole('button', { name: 'Sync now' })).toBeVisible({ timeout: 30_000 });
  await popup.getByRole('button', { name: 'Sync now' }).click();
  await expect(popup.getByText('Synced just now')).toBeVisible();
});

test('deleting the account in the browser needs the login and passphrase, signs out and removes the account', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-delete-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  await options.getByRole('tab', { name: 'Account' }).click();
  await options.getByText('Delete account', { exact: true }).first().click();

  // A wrong login or passphrase deletes nothing.
  await options.getByLabel('Type your login to confirm').fill('someone-else@example.com');
  await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await options.getByRole('button', { name: 'Delete account' }).click();
  await expect(options.getByRole('alert').filter({ hasText: /./ })).toBeVisible();
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  ubs(session, 'devices');

  await options.getByLabel('Type your login to confirm').fill(login);
  await options.getByRole('button', { name: 'Delete account' }).click();
  await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible({ timeout: 30_000 });

  // The account is gone from the server: nothing signs in to it, and the old session no longer works.
  expect(() => ubs(session, 'devices')).toThrow();
  const other = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  expect(() => ubs(other, 'login', '--server', server, '--login', login)).toThrow();
});

test('renaming this device in the browser shows on its card and on the other devices', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-rename-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  expect(ubs(session, 'devices')).toContain('E2E Chromium');

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  const rename = options.getByRole('button', { name: 'Rename E2E Chromium' });
  const field = options.getByRole('textbox', { name: 'New name for E2E Chromium' });
  // Escape and Cancel leave the name alone.
  await rename.click();
  await field.fill('Not this');
  await field.press('Escape');
  await rename.click();
  await options.getByRole('button', { name: 'Cancel' }).click();
  await expect(field).toHaveCount(0);
  await rename.click();
  await field.fill('Renamed Chromium');
  await field.press('Enter');
  await expect(options.locator('.card-head', { hasText: 'This device' })).toContainText('Renamed Chromium');
  await expect(options.locator('.device-row', { hasText: 'Renamed Chromium' })).toContainText('This device');
  await expect.poll(() => ubs(session, 'devices')).toContain('Renamed Chromium');
  expect(ubs(session, 'devices')).not.toContain('E2E Chromium');
  expect(ubs(session, 'devices')).not.toContain('Not this');
});

test('removing a device and signing out each take a second click', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-confirm-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  const remove = options.getByRole('button', { name: /^Remove ubs-cli/ });
  await remove.click();
  await options.getByRole('button', { name: 'Cancel' }).click();
  expect(ubs(session, 'devices')).toContain('ubs-cli');
  await remove.click();
  await options.getByRole('button', { name: 'Confirm', exact: true }).click();
  await expect(remove).toHaveCount(0);
  expect(() => ubs(session, 'devices')).toThrow();

  await options.getByRole('tab', { name: 'Account' }).click();
  const signOut = options.getByRole('button', { name: 'Sign out of this device' });
  await signOut.click();
  await options.getByRole('button', { name: 'Cancel' }).click();
  await signOut.click();
  await options.getByRole('button', { name: 'Confirm', exact: true }).click();
  await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible({ timeout: 15_000 });
});

test('replacing local data on sign-in asks first, and only the second button goes ahead', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-replace-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html#account`);
  await options.getByRole('button', { name: 'Sign out of this device' }).click();
  await options.getByRole('button', { name: 'Confirm', exact: true }).click();
  await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible({ timeout: 15_000 });

  await options.getByLabel('Server').fill(server);
  await options.getByLabel('Login (email or username)').fill(login);
  await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await options.getByLabel('Replace all data on this device').check();
  const signIn = options.getByRole('button', { name: 'Sign in', exact: true });
  const question = options.getByRole('group', { name: 'Confirm replacing local data' });
  await signIn.click();
  await expect(question).toBeVisible();
  // Enter in a field is not an answer.
  await options.getByLabel('Passphrase', { exact: true }).press('Enter');
  await question.getByRole('button', { name: 'Cancel' }).click();
  await expect(question).toHaveCount(0);
  await expect(signIn).toBeEnabled();
  await signIn.click();
  await question.getByRole('button', { name: 'Delete and continue' }).click();
  await expect(options.getByText(`Signed in as ${login}`)).toBeVisible({ timeout: 30_000 });
});

test('turning Open tabs off in the browser stops uploading them, turning it back on uploads again', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-toggle-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  const openTabs = options.getByRole('checkbox', { name: 'Open tabs' });
  await expect(openTabs).toBeChecked();
  await openTabs.uncheck();
  await expect(openTabs).not.toBeChecked();

  const offUrl = `${server}/v1/collections?opened-while-off`;
  await (await context.newPage()).goto(offUrl);
  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.getByRole('button', { name: 'Sync now' }).click();
  await expect(popup.getByText('Synced just now')).toBeVisible();
  const pulled = () => {
    try {
      return ubs(session, 'get', 'tabs');
    } catch {
      return '';
    }
  };
  expect(pulled()).not.toContain(offUrl);

  await openTabs.check();
  await expect(openTabs).toBeChecked();
  await expect
    .poll(
      async () => {
        await popup.evaluate(() => chrome.runtime.sendMessage({ type: 'syncNow' }));
        return pulled();
      },
      { timeout: 20_000 },
    )
    .toContain(offUrl);
});

test('the popup button sends the page in front to another device, and the label follows its progress', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-popup-send-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const cliDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('ubs-cli'))!
    .trim()
    .split(/\s+/)[0]!;
  expect(cliDevice).toBeTruthy();

  // The popup, opened as a tab, would be the active tab itself and hide the buttons; so
  // load it while a web page is the one in front.
  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  const sentUrl = `${server}/v1/collections?sent-from-popup`;
  const front = await context.newPage();
  await front.goto(sentUrl);
  await front.bringToFront();
  await popup.reload();
  const button = popup.getByRole('button', { name: /^ubs-cli/ });
  await expect(popup.getByRole('heading', { name: 'Send this tab to' })).toBeVisible();
  await button.click();
  await expect(popup.getByRole('button', { name: /^(Sent|Queued) to ubs-cli/ })).toBeVisible();

  await expect.poll(() => ubs(session, 'commands'), { timeout: 15_000 }).toContain(sentUrl);
});

test('a tab sent from another device opens in the background and a notification points at it', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-notify-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Chromium'))!
    .trim()
    .split(/\s+/)[0]!;

  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.bringToFront();
  const sentUrl = `${server}/v1/collections?sent-with-notification`;
  const opened = context.waitForEvent('page', { predicate: (p) => p.url() === sentUrl, timeout: 15_000 });
  ubs(session, 'send-tab', browserDevice, sentUrl, '--title', 'Sent with a notification');
  await opened;

  const notices = () =>
    popup.evaluate(
      () => new Promise<number>((resolve) => chrome.notifications.getAll((all) => resolve(Object.keys(all).length))),
    );
  // The tab opened behind the one in front: the popup page stays the active tab.
  const activeUrls = await popup.evaluate(async () => (await chrome.tabs.query({ active: true })).map((t) => t.url));
  expect(activeUrls).toContain(popup.url());
  expect(activeUrls).not.toContain(sentUrl);
  await expect.poll(notices, { timeout: 10_000 }).toBeGreaterThan(0);
});

test('on a server that needs an invite, sign-up asks for the code and refuses a wrong one', async () => {
  const invite = 'E2E-INVITE-CODE-0123456789';
  const invited = await startDevServer({ UBS_DEV_INVITE_CODE: invite });
  try {
    const login = `e2e-invite-${Date.now()}@example.com`;
    const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
    const options = await context.newPage();
    await options.goto(`chrome-extension://${new URL(worker.url()).host}/options.html`);
    await options.getByRole('tab', { name: 'Create account' }).click();
    await options.getByLabel('Server').fill(invited.url);
    await options.getByLabel('Login (email or username)').fill(login);
    await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
    await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
    await options.getByLabel('Name for this device').fill('E2E Chromium');
    // The server says it needs one, so the field is required and says so.
    const code = options.getByLabel('Invite code', { exact: true });
    await expect(code).toBeVisible();
    await code.fill('E2E-WRONG-CODE-0123456789');
    await options.getByRole('button', { name: 'Create account' }).click();
    await expect(options.getByRole('alert').filter({ hasText: /./ })).toBeVisible({ timeout: 15_000 });
    await expect(options.locator('.recovery')).toHaveCount(0);

    await code.fill(invite);
    await options.getByRole('button', { name: 'Create account' }).click();
    await expect(options.locator('.recovery')).toHaveText(/^([A-Z2-7]{4}-){13}[A-Z2-7]{4}$/, { timeout: 30_000 });
    await options.getByRole('button', { name: 'I saved it' }).click();
    await expect(options.getByText(`Signed in as ${login}`)).toBeVisible();
  } finally {
    await invited.stop();
  }
});

test('pairing: when the other device gives up, Chromium says so and starts over', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-pair-cancel-${Date.now()}@example.com`;
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'signup', '--server', server, '--login', login);

  const offer = ubsLive(session, 'pair-offer');
  const code = await offer.waitFor(/Pairing code: (\S+)/);
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const options = await context.newPage();
  await options.goto(`chrome-extension://${new URL(worker.url()).host}/options.html`);
  await options.getByRole('button', { name: 'Pair with a device' }).click();
  await options.getByLabel('Pairing code').fill(code);
  await options.getByLabel('Server').fill(server);
  await options.getByRole('button', { name: /^Continue to / }).click();
  await options.getByRole('button', { name: 'Join', exact: true }).click();
  await expect(options.locator('.sas')).toHaveText(/\d/, { timeout: 20_000 });
  await offer.waitFor(/wants to join/);

  // The CLI is given the wrong number until it gives up on the offer.
  const shown = ((await options.locator('.sas').textContent()) ?? '').replace(/\\s/g, '');
  const wrong = shown === '000000' ? '111111' : '000000';
  for (let i = 0; i < 3; i++) offer.child.stdin.write(`${wrong}\n`);
  await offer.exited;
  await expect(options.getByText('The other device cancelled, or the code expired.')).toBeVisible({ timeout: 30_000 });
  await options.getByRole('button', { name: 'Start over' }).click();
  // Back at the first step, with the stale code gone.
  await expect(options.getByLabel('Pairing code')).toBeVisible();
  await expect(options.locator('.sas')).toHaveCount(0);
});

/** A TCP forwarder in front of `target`, which can be cut and restored on the same port. */
async function flakyProxy(target: URL) {
  const sockets = new Set<Socket>();
  const make = () =>
    createTcpServer((client) => {
      const upstream = createConnection({ host: target.hostname, port: Number(target.port) });
      for (const s of [client, upstream]) {
        sockets.add(s);
        s.on('close', () => sockets.delete(s));
        s.on('error', () => s.destroy());
      }
      client.pipe(upstream).pipe(client);
    });
  let listener = make();
  await new Promise<void>((resolve) => listener.listen(0, '127.0.0.1', resolve));
  const port = (listener.address() as AddressInfo).port;
  return {
    url: `http://127.0.0.1:${port}`,
    async cut() {
      for (const s of sockets) s.destroy();
      await new Promise((resolve) => listener.close(resolve));
    },
    async restore() {
      listener = make();
      await new Promise<void>((resolve) => listener.listen(port, '127.0.0.1', resolve));
    },
    async stop() {
      // close() waits for open connections, and the browser keeps some alive.
      for (const s of sockets) s.destroy();
      await new Promise((resolve) => listener.close(resolve));
    },
  };
}

test('a sync with no connection reports the failure, and the next one after it returns carries on', async () => {
  const real = process.env.UBS_E2E_SERVER!;
  const proxy = await flakyProxy(new URL(real));
  try {
    const login = `e2e-offline-${Date.now()}@example.com`;
    const extensionUrl = await signUpInBrowser(proxy.url, login);
    const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
    ubs(session, 'login', '--server', real, '--login', login);

    // A new device syncs nothing until opted in, so nothing would need the connection.
    const options = await context.newPage();
    await options.goto(`${extensionUrl}/options.html`);
    await options.getByRole('checkbox', { name: 'Open tabs' }).check();
    const popup = await context.newPage();
    await popup.goto(`${extensionUrl}/popup.html`);
    await popup.getByRole('button', { name: 'Sync now' }).click();
    await expect(popup.getByText('Synced just now')).toBeVisible();

    await proxy.cut();
    await popup.getByRole('button', { name: 'Sync now' }).click();
    await expect(popup.getByText(/^(Offline, will retry|Sync failed)/)).toBeVisible({ timeout: 30_000 });

    await proxy.restore();
    await popup.getByRole('button', { name: 'Sync now' }).click();
    await expect(popup.getByText('Synced just now')).toBeVisible({ timeout: 30_000 });
    await expect(popup.getByText(/^(Offline, will retry|Sync failed)/)).toHaveCount(0);
  } finally {
    await proxy.stop().catch(() => undefined);
  }
});

test('files go both ways between Chromium and a CLI device, only to devices that accept them', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-files-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const cliDevice = ubs(session, 'device-id').trim();
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Chromium'))!
    .trim()
    .split(/\s+/)[0]!;
  const dir = mkdtempSync(path.join(tmpdir(), 'ubs-e2e-files-'));
  // Over a MiB, so it travels in more than one chunk.
  const data = Buffer.alloc(1024 * 1024 + 4321, 0);
  for (let i = 0; i < data.length; i++) data[i] = (i * 31) % 256;

  // 1. The browser doesn't accept files yet, so the CLI refuses to send one.
  writeFileSync(path.join(dir, 'from-cli.bin'), data);
  expect(() => ubs(session, 'send-file', browserDevice, path.join(dir, 'from-cli.bin'))).toThrow();

  // 2. Turned on in the settings page, the CLI's file arrives in Downloads by itself.
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByLabel('Receive files on this device').check();
  await expect(options.getByText(/Your other devices can send files up to 1 GiB here/)).toBeVisible();
  await expect
    .poll(() => ubs(session, 'devices'), { timeout: 10_000 })
    .toMatch(new RegExp(`${browserDevice}.*receives files`));
  ubs(session, 'send-file', browserDevice, path.join(dir, 'from-cli.bin'));
  // Playwright keeps downloads under names of its own, so this matches on the bytes, not the name.
  await expect
    .poll(async () => (await options.evaluate(() => chrome.downloads.search({ state: 'complete' })))[0], {
      timeout: 20_000,
    })
    .toMatchObject({ fileSize: data.length });
  const [download] = await options.evaluate(() => chrome.downloads.search({ state: 'complete' }));
  expect(readFileSync(download!.filename).equals(data)).toBe(true);

  // 3. The popup's Shared tab lists the file it received, and offers sending files once
  // another device accepts them, listing only that one.
  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.getByRole('tab', { name: 'Shared' }).click({ timeout: 15_000 });
  await expect(popup.getByText(/^File, .* · from .*, saved to Downloads$/)).toBeVisible();
  await expect(popup.getByText('Send files to')).toHaveCount(0);
  ubs(session, 'receive-files', 'true');
  await popup.getByRole('button', { name: 'Sync now' }).click();
  const targets = popup.locator('.send button');
  await expect(targets).toHaveCount(1);
  await expect(targets).toHaveAttribute('aria-pressed', 'true');

  // 4. Files chosen or dropped there add to the list rather than replace it, and can be taken
  // off it again. Only the one left goes.
  await popup.locator('input[type=file]').setInputFiles({
    name: 'from-browser.bin',
    mimeType: 'application/octet-stream',
    buffer: data,
  });
  await popup
    .locator('input[type=file]')
    .setInputFiles({ name: 'second.txt', mimeType: 'text/plain', buffer: Buffer.from('2') });
  const dropped = await popup.evaluateHandle(() => {
    const transfer = new DataTransfer();
    transfer.items.add(new File(['3'], 'dropped.txt', { type: 'text/plain' }));
    return transfer;
  });
  await popup.locator('.drop-zone').dispatchEvent('dragover', { dataTransfer: dropped });
  await expect(popup.locator('.drop-zone')).toHaveClass(/dragging/);
  await popup.locator('.drop-zone').dispatchEvent('drop', { dataTransfer: dropped });
  await expect(popup.locator('.file-list li')).toHaveText([/^from-browser\.bin/, /^second\.txt/, /^dropped\.txt/]);
  await popup.getByRole('button', { name: 'Remove second.txt' }).click();
  await popup.getByRole('button', { name: 'Remove dropped.txt' }).click();
  await popup.getByRole('button', { name: 'Send 1 file' }).click();
  await expect(popup.getByText(/^File, .* · sent to /)).toBeVisible({ timeout: 20_000 });
  const inbox = ubs(session, 'commands', '--ack', '--save-to', dir);
  expect(inbox).toContain(`E2E Chromium\tfile\tfrom-browser.bin\t${data.length} bytes`);
  expect(readFileSync(path.join(dir, 'from-browser.bin')).equals(data)).toBe(true);
  expect(cliDevice).not.toBe(browserDevice);

  // 5. One cancelled before the CLI fetches it is deleted from the server; the CLI skips it.
  await popup
    .locator('input[type=file]')
    .setInputFiles({ name: 'second-thoughts.txt', mimeType: 'text/plain', buffer: Buffer.from('oops') });
  await popup.getByRole('button', { name: 'Send 1 file' }).click();
  const row = popup.locator('.share-list li', { hasText: 'second-thoughts.txt' });
  await expect(row.getByText(/sent to /)).toBeVisible({ timeout: 20_000 });
  await row.getByRole('button', { name: 'Cancel' }).click();
  await expect(row.getByText(/cancelled before .* got it/)).toBeVisible();
  expect(ubs(session, 'commands', '--ack', '--save-to', dir)).toContain('second-thoughts.txt');
  expect(() => readFileSync(path.join(dir, 'second-thoughts.txt'))).toThrow();
  expect(ubs(session, 'commands', '--ack', '--save-to', dir)).not.toContain('second-thoughts.txt');

  // 6. A page that closes after announcing a file but before copying it: listed as not sent,
  // with nothing to retry, rather than lost without a word.
  const closing = await context.newPage();
  await closing.goto(`${extensionUrl}/popup.html`);
  await closing.evaluate(
    (deviceId) =>
      new Promise((resolve) => {
        const port = chrome.runtime.connect({ name: 'file-handover' });
        port.onMessage.addListener(resolve);
        port.postMessage({
          deviceId,
          files: [{ id: crypto.randomUUID(), name: 'never-copied.txt', size: 3, type: 'text/plain' }],
        });
      }),
    cliDevice,
  );
  await closing.close();
  const lost = popup.locator('.share-list li', { hasText: 'never-copied.txt' });
  await expect(lost.getByText(/not sent \(The page closed before it was handed over; choose it again\)/)).toBeVisible();
  await expect(lost.getByRole('button', { name: 'Retry' })).toHaveCount(0);
});

test('pairing: Chromium shows a code, the CLI joins with its link', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-pair-offer-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');

  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByRole('button', { name: 'Pair a new device' }).click();
  await expect(options.locator('.qr svg')).toBeVisible();
  await expect(options.getByText(/Anyone who scans this can ask to join your account/)).toBeVisible();
  const code = (await options.locator('.pairing-code').textContent())!.trim();

  const joining = ubsLive(session, 'pair-join', `${server}/pair#${code}`);
  expect(await joining.waitFor(/Joining (\S+)'s account/)).toBe(login);
  const sas = await joining.waitFor(/Enter this number on the other device: (\d{6})/);
  await expect(options.getByText(/wants to join your account/)).toBeVisible();
  const number = options.getByLabel('Enter the 6-digit number it shows');
  // A wrong number costs one of three tries.
  await number.fill(String((Number(sas) + 1) % 1_000_000).padStart(6, '0'));
  await options.getByRole('button', { name: 'Add device' }).click();
  await expect(options.getByText(/2 tries left/)).toBeVisible();
  await number.fill(`${sas.slice(0, 3)} ${sas.slice(3)}`);
  await options.getByRole('button', { name: 'Add device' }).click();
  await expect(options.getByText(/^Added /)).toBeVisible();
  // Another device can be added without reloading.
  await expect(options.getByRole('button', { name: 'Pair a new device' })).toBeVisible();

  expect(await joining.exited).toBe(0);
  expect(ubs(session, 'devices')).toContain('E2E Chromium');
});

for (const entry of ['typed', 'scanned'] as const) {
  test(`pairing: the CLI shows a code, Chromium joins (code ${entry})`, async () => {
    const server = process.env.UBS_E2E_SERVER!;
    const login = `e2e-pair-join-${entry}-${Date.now()}@example.com`;
    const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
    ubs(session, 'signup', '--server', server, '--login', login);

    const offer = ubsLive(session, 'pair-offer');
    const link = await offer.waitFor(/Pairing link: (\S+)/);
    const code = await offer.waitFor(/Pairing code: (\S+)/);
    const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
    const options = await context.newPage();
    await options.goto(`chrome-extension://${new URL(worker.url()).host}/options.html`);
    await options.getByRole('button', { name: 'Pair with a device' }).click();
    if (entry === 'typed') {
      await options.getByLabel('Pairing code').fill(code);
      await options.getByLabel('Server').fill(server);
    } else {
      // Chromium on Linux has no native QR detector, so this runs ZXing from the extension.
      showOnCamera(link);
      await options.getByRole('button', { name: 'Scan QR code' }).click();
      // The link carries the server, so nothing needs typing.
      await expect(options.getByLabel('Server')).toHaveValue(server);
    }
    await options.getByRole('button', { name: /^Continue to / }).click();

    await expect(options.getByText(/'s account from /)).toContainText(login);
    await options.getByRole('button', { name: 'Join', exact: true }).click();
    // The number appears once the devices have exchanged keys.
    await expect(options.locator('.sas')).toHaveText(/\d/, { timeout: 20_000 });
    const shown = (await options.locator('.sas').textContent())!.replace(/\s/g, '');
    await offer.waitFor(/wants to join/);
    offer.child.stdin.write(`${shown}\n`);
    expect(await offer.exited).toBe(0);
    await expect(options.getByText(`Signed in as ${login}`)).toBeVisible({ timeout: 20_000 });
  });
}

test('the sign-in form marks the server reachable or not', async () => {
  const stub = createServer((req, res) =>
    res.end(req.url === '/v1/info' ? JSON.stringify({ api: 1, server: '0.3.0', min_client: '0.3.0' }) : 'ok'),
  );
  await new Promise<void>((resolve) => stub.listen(0, '127.0.0.1', resolve));
  try {
    const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
    const page = await context.newPage();
    await page.goto(`chrome-extension://${new URL(worker.url()).host}/options.html`);
    const server = page.getByLabel('Server');
    await server.fill(`http://127.0.0.1:${(stub.address() as AddressInfo).port}`);
    await server.blur();
    await expect(page.locator('.status')).toHaveText('\u2713');
    await server.fill('http://127.0.0.1:1');
    await server.blur();
    await expect(page.locator('.status')).toHaveText('\u2715');
  } finally {
    stub.close();
  }
});

// Opt-in: UBS_E2E_BIG_MIB=2048 npm run test:e2e -- -g 'large file'. Uploads are paced at
// 4 MiB/s after the first 32 MiB, so 2 GiB takes about 8.5 minutes each way. Run it with
// TMPDIR on a disk with room for the file four times over: the profile, its downloads and
// the server's database all go there.
test('a large file goes both ways between Chromium and a CLI device', async () => {
  const mib = Number(process.env.UBS_E2E_BIG_MIB ?? 0);
  test.skip(!mib, 'set UBS_E2E_BIG_MIB to run');
  const bytes = mib * 1024 * 1024;
  const transfer = (bytes / (4 * 1024 * 1024)) * 1000 + 120_000;
  test.setTimeout(2 * transfer + 300_000);
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-big-${Date.now()}@example.com`;
  const extensionUrl = await signUpInBrowser(server, login);
  const resp = await fetch(`${process.env.UBS_E2E_ADMIN}/admin/v1/accounts/${encodeURIComponent(login)}/limits`, {
    method: 'PUT',
    headers: { authorization: `Bearer ${DEV_ADMIN_TOKEN}`, 'content-type': 'application/json' },
    body: JSON.stringify({ quota_bytes: bytes + 64 * 1024 * 1024, max_file_bytes: bytes }),
  });
  expect(resp.status).toBe(204);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  ubs(session, 'receive-files', 'true');
  const cliDevice = ubs(session, 'device-id').trim();
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Chromium'))!
    .trim()
    .split(/\s+/)[0]!;
  const dir = mkdtempSync(path.join(tmpdir(), 'ubs-e2e-big-'));
  const source = path.join(dir, 'big.bin');
  execFileSync('head', ['-c', String(bytes), '/dev/urandom'], { stdio: ['ignore', openSync(source, 'w'), 'inherit'] });
  const expected = await sha256(source);
  const chromium = /chrom/i;
  const idle = residentMiB(chromium);

  // 1. CLI to browser: the extension stores each chunk in IndexedDB, then saves the joined file.
  const options = await context.newPage();
  await options.goto(`${extensionUrl}/options.html`);
  await options.getByLabel('Receive files on this device').check();
  await expect
    .poll(() => ubs(session, 'devices'), { timeout: 10_000 })
    .toMatch(new RegExp(`${browserDevice}.*receives files`));
  let watch = peakMemory(chromium);
  let started = Date.now();
  const sending = ubsLive(session, 'send-file', browserDevice, source);
  expect(await sending.exited).toBe(0);
  const uploaded = Date.now() - started;
  await expect
    .poll(async () => (await options.evaluate(() => chrome.downloads.search({ state: 'complete' })))[0], {
      timeout: transfer,
      intervals: [2_000],
    })
    .toMatchObject({ fileSize: bytes });
  const received = Date.now() - started - uploaded;
  const receivePeak = watch.stop();
  const [download] = await options.evaluate(() => chrome.downloads.search({ state: 'complete' }));
  expect(await sha256(download!.filename)).toBe(expected);
  rmSync(download!.filename);

  // 2. Browser to CLI: the popup puts the file in the outbox, and the background uploads it
  // with the popup closed, which an upload this long has to survive.
  const popup = await context.newPage();
  await popup.goto(`${extensionUrl}/popup.html`);
  await popup.getByRole('tab', { name: 'Shared' }).click({ timeout: 15_000 });
  await expect(popup.locator('.send button')).toHaveCount(1);
  watch = peakMemory(chromium);
  started = Date.now();
  await popup.locator('input[type=file]').setInputFiles(source);
  await popup.getByRole('button', { name: 'Send 1 file' }).click();
  // The popup copies the file into the outbox before the background takes over; closing it
  // sooner loses the send.
  await expect(popup.getByRole('button', { name: 'Send 1 file' })).toHaveCount(0, { timeout: 300_000 });
  const handedOver = Date.now() - started;
  await popup.close();
  const popupAgain = async () => {
    const page = await context.newPage();
    await page.goto(`${extensionUrl}/popup.html`);
    await page.getByRole('tab', { name: 'Shared' }).click({ timeout: 15_000 });
    const sent = await page.getByText(/^File, .* · sent to /).count();
    const failed = await page.getByText(/failed|Couldn’t/i).allTextContents();
    await page.close();
    if (failed.length) throw new Error(`upload failed: ${failed.join('; ')}`);
    return sent;
  };
  await expect.poll(popupAgain, { timeout: transfer, intervals: [15_000] }).toBe(1);
  const sent = Date.now() - started;
  const sendPeak = watch.stop();
  const out = mkdtempSync(path.join(tmpdir(), 'ubs-e2e-big-out-'));
  expect(ubs(session, 'commands', '--ack', '--save-to', out)).toContain(`\t${bytes} bytes`);
  expect(await sha256(path.join(out, 'big.bin'))).toBe(expected);
  expect(cliDevice).not.toBe(browserDevice);

  console.log(
    [
      `${mib} MiB file, Chromium at rest ${idle} MiB`,
      `CLI to browser: upload ${Math.round(uploaded / 1000)} s, then delivered in ${Math.round(received / 1000)} s; Chromium peak ${receivePeak} MiB`,
      `browser to CLI: ${Math.round(sent / 1000)} s, the popup handing over after ${Math.round(handedOver / 1000)} s; Chromium peak ${sendPeak} MiB`,
    ].join('\n'),
  );
  rmSync(dir, { recursive: true });
  rmSync(out, { recursive: true });
});
