// The Firefox build in real Firefox, against the real server and the Rust `ubs` CLI
// as a second device. Playwright can't load an extension into Firefox, so this spec
// drives Firefox with Puppeteer over WebDriver BiDi, still under Playwright's runner
// and dev server. Install the browser with `npx puppeteer browsers install firefox`.
import { expect, test } from '@playwright/test';
import { type ChildProcessWithoutNullStreams, execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { createReadStream, mkdtempSync, openSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import puppeteer, { type Browser, type ElementHandle, type Page } from 'puppeteer';

import { DEV_ADMIN_TOKEN, repoRoot } from '../tests/dev-server';
import { peakMemory, residentMiB, sha256 } from './measure';

/** The extension API inside `page.evaluate` on an extension page. */
declare const chrome: {
  runtime: { sendMessage(message: unknown): Promise<unknown> };
  history: {
    addUrl(details: { url: string }): Promise<void>;
    getVisits(details: { url: string }): Promise<Array<{ visitTime?: number }>>;
  };
  bookmarks: {
    search(query: { url: string }): Promise<Array<{ id: string; parentId?: string }>>;
    create(details: { parentId: string; title: string; url: string }): Promise<{ id: string }>;
  };
  downloads: { search(query: { state?: string }): Promise<Array<{ filename: string; fileSize: number }>> };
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

/** Runs `ubs` in the background, collecting its output so tests can wait for lines. */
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
  // Waits for the box: after signing in, the settings it belongs to render a moment later.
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

let browser: Browser;

test.beforeEach(async () => {
  browser = await puppeteer.launch({
    browser: 'firefox',
    // WebDriver BiDi only reaches moz-extension pages with system access.
    args: ['-remote-allow-system-access'],
    extraPrefsFirefox: {
      'extensions.webextensions.uuids': JSON.stringify({ [ADDON_ID]: EXTENSION_UUID }),
      // Received files are saved here, without asking where.
      'browser.download.dir': mkdtempSync(path.join(tmpdir(), 'ubs-e2e-firefox-downloads-')),
      'browser.download.folderList': 2,
      'browser.download.useDownloadDir': true,
    },
  });
  await browser.installExtension(extensionPath);
});

test.afterEach(() => browser?.close());

/** Creates an account through the options page, which it returns. */
async function signUpInBrowser(server: string, login: string): Promise<Page> {
  const options = await openExtensionPage(browser, 'options.html');
  await click(options, '[role=tab]', 'Create account');
  await fill(options, 'Server', server);
  await fill(options, 'Login (email or username)', login);
  await fill(options, 'Passphrase', PASSPHRASE);
  await fill(options, 'Confirm passphrase', PASSPHRASE);
  await fill(options, 'Name for this device', 'E2E Firefox');
  // The server check's result moves the button down when it arrives; a click before then can miss.
  await options.waitForSelector('::-p-text(Server reachable.)');
  await click(options, 'button[type=submit]', 'Create account');
  await options.waitForSelector('.recovery', { timeout: 30_000 });
  expect(await options.$eval('.recovery', (el) => el.textContent)).toMatch(/^([A-Z2-7]{4}-){13}[A-Z2-7]{4}$/);
  await click(options, 'button', 'I saved it');
  await options.waitForSelector(`::-p-text(Signed in as ${login})`);
  return options;
}

test('the Firefox build signs up and syncs tabs and bookmarks with a CLI device', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-${Date.now()}@example.com`;
  const options = await signUpInBrowser(server, login);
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

test('Firefox history goes both ways with a CLI device, with the visit dates kept', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-history-${Date.now()}@example.com`;
  const options = await signUpInBrowser(server, login);
  await check(options, 'History');
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);

  const remoteUrl = 'https://example.org/visited-on-the-cli';
  const visit = Date.now() - 3 * 3600_000;
  ubs(
    session,
    'put',
    'history',
    remoteUrl,
    JSON.stringify({ url: remoteUrl, title: 'Visited on the CLI', visits: [visit] }),
  );
  const ownUrl = 'https://example.org/visited-in-firefox';
  await options.evaluate((url) => chrome.history.addUrl({ url }), ownUrl);

  await expect
    .poll(
      async () => {
        await options.evaluate(() => chrome.runtime.sendMessage({ type: 'syncNow' }));
        return options.evaluate(
          async (url) => (await chrome.history.getVisits({ url })).map((v) => v.visitTime ?? 0),
          remoteUrl,
        );
      },
      { timeout: 20_000 },
    )
    .toContainEqual(expect.closeTo(visit, -3));
  await expect.poll(() => ubs(session, 'get', 'history'), { timeout: 20_000 }).toContain(ownUrl);
});

test('Firefox follows along when another device removes it', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-removed-${Date.now()}@example.com`;
  const options = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Firefox'))!
    .trim()
    .split(/\s+/)[0]!;

  ubs(session, 'revoke', browserDevice);
  // The push channel tells the background at once; the open page switches without a reload.
  await options.waitForSelector('::-p-text(removed from the account on another device)', { timeout: 20_000 });
  await options.waitForSelector('::-p-text(Set up sync)');
});

test('pairing: the CLI shows a code, Firefox joins with it', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-pair-${Date.now()}@example.com`;
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'signup', '--server', server, '--login', login);

  const offer = ubsLive(session, 'pair-offer');
  const code = await offer.waitFor(/Pairing code: (\S+)/);
  const options = await openExtensionPage(browser, 'options.html');
  await click(options, 'button', 'Pair with a device');
  await fill(options, 'Pairing code', code);
  await fill(options, 'Server', server);
  await click(options, 'button', 'Continue to');
  await options.waitForSelector(`::-p-text(${login})`);
  await click(options, 'button', 'Join');
  await options.waitForSelector('.sas', { timeout: 20_000 });
  await expect.poll(() => options.$eval('.sas', (el) => /\d/.test(el.textContent ?? ''))).toBe(true);
  const shown = (await options.$eval('.sas', (el) => el.textContent ?? '')).replace(/\s/g, '');
  await offer.waitFor(/wants to join/);
  offer.child.stdin.write(`${shown}\n`);
  expect(await offer.exited).toBe(0);
  await options.waitForSelector(`::-p-text(Signed in as ${login})`, { timeout: 20_000 });
});

test('pairing: Firefox shows a code, the CLI joins with its link', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-offer-${Date.now()}@example.com`;
  const options = await signUpInBrowser(server, login);
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');

  await click(options, 'button', 'Show a code for a new device');
  await options.waitForSelector('.pairing-code');
  const code = ((await options.$eval('.pairing-code', (el) => el.textContent)) ?? '').trim();
  const joining = ubsLive(session, 'pair-join', `${server}/pair#${code}`);
  expect(await joining.waitFor(/Joining (\S+)'s account/)).toBe(login);
  const sas = await joining.waitFor(/Enter this number on the other device: (\d{6})/);
  await options.waitForSelector('::-p-text(wants to join your account)');
  await fill(options, 'Enter the 6-digit number it shows', sas);
  await click(options, 'button', 'Add device');
  await options.waitForSelector('::-p-text(Added )');
  expect(await joining.exited).toBe(0);
  expect(ubs(session, 'devices')).toContain('E2E Firefox');
});

// UBS_E2E_BIG_MIB=2048 sends a file that size instead, as the Chromium large-file test does.
test('files go both ways between Firefox and a CLI device', async () => {
  const mib = Number(process.env.UBS_E2E_BIG_MIB ?? 0);
  // Over a MiB by default, so it travels in more than one chunk.
  const bytes = mib ? mib * 1024 * 1024 : 1024 * 1024 + 4321;
  const transfer = (bytes / (4 * 1024 * 1024)) * 1000 + 20_000;
  test.setTimeout(2 * transfer + 120_000);
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-firefox-files-${Date.now()}@example.com`;
  const options = await signUpInBrowser(server, login);
  if (mib) {
    const url = `${process.env.UBS_E2E_ADMIN}/admin/v1/accounts/${encodeURIComponent(login)}/limits`;
    const resp = await fetch(url, {
      method: 'PUT',
      headers: { authorization: `Bearer ${DEV_ADMIN_TOKEN}`, 'content-type': 'application/json' },
      body: JSON.stringify({ quota_bytes: bytes + 64 * 1024 * 1024, max_file_bytes: bytes }),
    });
    expect(resp.status).toBe(204);
  }
  const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-e2e-')), 'session.json');
  ubs(session, 'login', '--server', server, '--login', login);
  ubs(session, 'receive-files', 'true');
  const browserDevice = ubs(session, 'devices')
    .split('\n')
    .find((line) => line.includes('E2E Firefox'))!
    .trim()
    .split(/\s+/)[0]!;
  const dir = mkdtempSync(path.join(tmpdir(), 'ubs-e2e-files-'));
  const source = path.join(dir, 'from-cli.bin');
  if (mib) {
    execFileSync('head', ['-c', String(bytes), '/dev/urandom'], {
      stdio: ['ignore', openSync(source, 'w'), 'inherit'],
    });
  } else {
    writeFileSync(source, Buffer.from(Array.from({ length: bytes }, (_, i) => (i * 31) % 256)));
  }
  const expected = await sha256(source);
  const firefox = /firefox/i;
  const idle = residentMiB(firefox);

  // 1. CLI to Firefox: turned on in the settings page, the file is saved to Downloads by itself.
  await check(options, 'Receive files on this device');
  await expect
    .poll(() => ubs(session, 'devices'), { timeout: 10_000 })
    .toMatch(new RegExp(`${browserDevice}.*receives files`));
  let watch = peakMemory(firefox);
  let started = Date.now();
  ubs(session, 'send-file', browserDevice, source);
  const uploaded = Date.now() - started;
  await expect
    .poll(async () => (await options.evaluate(() => chrome.downloads.search({ state: 'complete' })))[0], {
      timeout: transfer,
      intervals: [1_000],
    })
    .toMatchObject({ fileSize: bytes });
  const received = Date.now() - started - uploaded;
  const receivePeak = watch.stop();
  const [download] = await options.evaluate(() => chrome.downloads.search({ state: 'complete' }));
  expect(await sha256(download!.filename)).toBe(expected);
  rmSync(download!.filename);

  // 2. Firefox to CLI. Firefox closes the popup when a file picker opens, so the popup's Shared
  // tab sends you to the settings page's, which offers the CLI once it accepts files.
  await options.evaluate(() => chrome.runtime.sendMessage({ type: 'syncNow' }));
  const shared = await openExtensionPage(browser, 'options.html#shared');
  await shared.waitForSelector('.send button');
  expect(await shared.$$eval('.send button', (buttons) => buttons.length)).toBe(1);
  watch = peakMemory(firefox);
  started = Date.now();
  // WebDriver BiDi can't set a file input on an extension page, so the file is dropped instead,
  // fetched from here so it needn't pass through the protocol.
  const files = createServer((_, res) => createReadStream(source).pipe(res)).listen(0, '127.0.0.1');
  await once(files, 'listening');
  await shared.evaluate(
    async (url) => {
      const blob = await (await fetch(url)).blob();
      const dataTransfer = new DataTransfer();
      dataTransfer.items.add(new File([blob], 'from-cli.bin', { type: 'application/octet-stream' }));
      const zone = document.querySelector('.drop-zone')!;
      for (const type of ['dragover', 'drop']) {
        zone.dispatchEvent(new DragEvent(type, { dataTransfer, bubbles: true, cancelable: true }));
      }
    },
    `http://127.0.0.1:${(files.address() as AddressInfo).port}/from-cli.bin`,
  );
  files.close();
  await click(shared, 'button', 'Send 1 file');
  await shared.waitForFunction(
    () => [...document.querySelectorAll('li *')].some((el) => /^File, .* · sent to /.test(el.textContent!.trim())),
    { timeout: transfer, polling: 1_000 },
  );
  const sent = Date.now() - started;
  const sendPeak = watch.stop();
  const out = mkdtempSync(path.join(tmpdir(), 'ubs-e2e-files-out-'));
  expect(ubs(session, 'commands', '--ack', '--save-to', out)).toContain(
    `E2E Firefox\tfile\tfrom-cli.bin\t${bytes} bytes`,
  );
  expect(await sha256(path.join(out, 'from-cli.bin'))).toBe(expected);

  console.log(
    [
      `${Math.round(bytes / 1024 / 1024)} MiB file, Firefox at rest ${idle} MiB`,
      `CLI to Firefox: upload ${Math.round(uploaded / 1000)} s, then delivered in ${Math.round(received / 1000)} s; Firefox peak ${receivePeak} MiB`,
      `Firefox to CLI: ${Math.round(sent / 1000)} s; Firefox peak ${sendPeak} MiB`,
    ].join('\n'),
  );
  rmSync(dir, { recursive: true });
  rmSync(out, { recursive: true });
});
