// Takes the store screenshots (`store/screenshots/`, 1280x800, and the 440x280 promo tile): the
// real extension in Chromium against the dev server, with sample devices, tabs and history, then
// framed with a headline. Run with `npm run store:screenshots`; the normal e2e run skips it.
import { chromium, expect, test, type BrowserContext, type Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

import { repoRoot } from '../../tests/dev-server';

const OUT = path.join(repoRoot, 'store/screenshots');
const RAW = path.join(import.meta.dirname, '../../test-results/store-raw');
const extensionPath = path.resolve(import.meta.dirname, '../../.output/chrome-mv3-e2e');
const PASSPHRASE = 'correct horse battery staple';
const SHOWN_SERVER = 'https://sync.example.com';
const SHOWN_LOGIN = 'alex@example.com';
declare const chrome: any;

function ubs(session: string, ...args: string[]) {
  return execFileSync(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: session, UBS_PASSPHRASE: PASSPHRASE },
    encoding: 'utf8',
  });
}

const tab = (url: string, title: string) => ({ url, title, pinned: false });

/** Shows the example server and login instead of the dev server's address and the test login. */
async function disguise(page: Page, server: string, login: string) {
  await page.evaluate(
    ([server, login, shownServer, shownLogin]) => {
      for (const field of document.querySelectorAll<HTMLInputElement>('input[readonly]')) field.value = shownServer!;
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        n.textContent = n.textContent!.replace(server!, shownServer!).replace(login!, shownLogin!);
      }
    },
    [server, login, SHOWN_SERVER, SHOWN_LOGIN],
  );
}

/** Signs up, adds two CLI devices with tabs and history, and fills the Shared list. */
async function seed(context: BrowserContext, ext: string, server: string, login: string) {
  const options = await context.newPage();
  await options.goto(`${ext}/options.html`);
  await options.getByRole('tab', { name: 'Create account' }).click();
  await options.getByLabel('Server').fill(server);
  await options.getByLabel('Login (email or username)').fill(login);
  await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
  await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
  await options.getByLabel('Name for this device').fill('Laptop (Chrome)');
  await options.getByRole('button', { name: 'Create account' }).click();
  await expect(options.locator('.recovery')).toBeVisible({ timeout: 30_000 });
  await options.getByRole('button', { name: 'I saved it' }).click();
  for (const name of ['Open tabs', 'History (last 90 days)', 'Bookmarks']) await options.getByLabel(name).check();

  const dir = mkdtempSync(path.join(tmpdir(), 'ubs-store-'));
  const phone = path.join(dir, 'phone.json');
  const desktop = path.join(dir, 'desktop.json');
  ubs(phone, 'login', '--server', server, '--login', login);
  ubs(desktop, 'login', '--server', server, '--login', login);
  ubs(phone, 'receive-files', 'true');
  const phoneId = ubs(phone, 'device-id').trim();
  const desktopId = ubs(desktop, 'device-id').trim();
  for (const [deviceId, name] of [
    [phoneId, 'Pixel 8 (Firefox)'],
    [desktopId, 'Desktop (Firefox)'],
  ]) {
    await options.evaluate(
      ([deviceId, name]) => chrome.runtime.sendMessage({ type: 'renameDevice', deviceId, name }),
      [deviceId, name],
    );
  }
  const now = Date.now();
  const tabs = (session: string, id: string, name: string, windows: object[][]) =>
    ubs(
      session,
      'put',
      'tabs',
      id,
      JSON.stringify({ deviceId: id, deviceName: name, browser: 'firefox', updated: now - 120_000, windows }),
      '--raw-id',
    );
  tabs(phone, phoneId, 'Pixel 8 (Firefox)', [
    [
      tab('https://en.wikipedia.org/wiki/End-to-end_encryption', 'End-to-end encryption - Wikipedia'),
      tab('https://www.openstreetmap.org/#map=13/52.5200/13.4050', 'OpenStreetMap'),
      tab('https://news.ycombinator.com/', 'Hacker News'),
    ],
  ]);
  tabs(desktop, desktopId, 'Desktop (Firefox)', [
    [
      tab('https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions', 'Browser extensions | MDN'),
      tab('https://github.com/rust-lang/rust', 'rust-lang/rust: Empowering everyone to build reliable software'),
      tab('https://doc.rust-lang.org/book/', 'The Rust Programming Language'),
      tab('https://www.sqlite.org/wal.html', 'Write-Ahead Logging - SQLite'),
    ],
  ]);

  const m = 60_000;
  const entry = (x: object) => ({ deviceId: phoneId, deviceName: 'Pixel 8 (Firefox)', at: now, changed: now, ...x });
  const sent = { direction: 'sent' };
  await options.evaluate(
    (entries) => chrome.storage.session.set({ shareHistory: entries }),
    [
      entry({
        ...sent,
        id: 's1',
        commandId: 's1',
        kind: 'file',
        title: 'boarding-pass.pdf',
        size: 184_320,
        status: 'saved',
        changed: now - m,
      }),
      entry({
        ...sent,
        id: 's2',
        commandId: 's2',
        kind: 'tab',
        title: 'Fearless Concurrency - The Rust Programming Language',
        url: 'https://doc.rust-lang.org/book/ch16-00-concurrency.html',
        status: 'opened',
        changed: now - 4 * m,
      }),
      entry({
        ...sent,
        id: 's3',
        commandId: 's3',
        kind: 'tab',
        title: 'Write-Ahead Logging - SQLite',
        url: 'https://www.sqlite.org/wal.html',
        deviceId: desktopId,
        deviceName: 'Desktop (Firefox)',
        status: 'sent',
        changed: now - 12 * m,
      }),
      entry({
        id: 'r1',
        direction: 'received',
        kind: 'tab',
        title: 'OpenStreetMap',
        url: 'https://www.openstreetmap.org/',
        status: 'opened',
        changed: now - 20 * m,
      }),
      entry({
        id: 'r2',
        direction: 'received',
        kind: 'file',
        title: 'IMG_20261025_1422.jpg',
        size: 3_481_221,
        status: 'saved',
        downloadId: 1,
        changed: now - 45 * m,
      }),
    ],
  );
  return options;
}

/** Screenshots of the extension's own pages, at twice the size for sharp scaling. */
async function captureRaw(context: BrowserContext, ext: string, server: string, login: string) {
  const options = await seed(context, ext, server, login);

  const popup = await context.newPage();
  await popup.setViewportSize({ width: 388, height: 540 });
  await popup.goto(`${ext}/popup.html`);
  await popup.getByRole('button', { name: 'Sync now' }).click();
  await expect(popup.getByText('Synced just now')).toBeVisible({ timeout: 15_000 });
  await popup.reload();
  await popup.getByRole('tab', { name: 'Open tabs' }).click();
  await expect(popup.locator('summary', { hasText: /^Desktop \(Firefox\)/ })).toBeVisible({ timeout: 15_000 });
  await popup.screenshot({ path: `${RAW}/popup-open-tabs.png` });
  await popup.getByRole('tab', { name: 'Shared' }).click();
  await expect(popup.getByText('Send files to')).toBeVisible({ timeout: 15_000 });
  // Off the tab just clicked, so it isn't drawn hovered.
  await popup.mouse.move(0, 0);
  await popup.screenshot({ path: `${RAW}/popup-shared.png`, fullPage: true });

  const settings = await context.newPage();
  await settings.setViewportSize({ width: 480, height: 1000 });
  await settings.goto(`${ext}/options.html`);
  await expect(settings.getByText('Pixel 8 (Firefox)').first()).toBeVisible({ timeout: 15_000 });
  await disguise(settings, server, login);
  await settings.screenshot({ path: `${RAW}/settings.png` });
  await settings.getByRole('button', { name: 'Pair a new device' }).click();
  await expect(settings.locator('.qr svg')).toBeVisible();
  await disguise(settings, server, login);
  await settings.locator('.pairing-flow').screenshot({ path: `${RAW}/pairing.png` });

  // Firefox for Android keeps a received file until it is saved from Shared.
  await options.evaluate(async () => {
    const db: IDBDatabase = await new Promise((resolve, reject) => {
      const r = indexedDB.open('ubs-files');
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(r.error);
    });
    const tx = db.transaction('inbox', 'readwrite');
    tx.objectStore('inbox').put(new Blob(['%PDF-1.7 sample']), ['w1', 0]);
    await new Promise((resolve) => (tx.oncomplete = resolve));
    const { shareHistory } = await chrome.storage.session.get('shareHistory');
    const at = Date.now();
    await chrome.storage.session.set({
      shareHistory: [
        {
          id: 'w1',
          direction: 'received',
          kind: 'file',
          title: 'lease-agreement.pdf',
          size: 412_903,
          mime: 'application/pdf',
          chunks: 1,
          deviceId: 'd',
          deviceName: 'Laptop (Chrome)',
          at,
          changed: at,
          status: 'received',
        },
        ...shareHistory,
      ],
    });
  });
  const phone = await context.newPage();
  await phone.setViewportSize({ width: 390, height: 780 });
  await phone.goto(`${ext}/options.html#shared`);
  await expect(phone.getByRole('link', { name: 'Save' })).toBeVisible({ timeout: 15_000 });
  await disguise(phone, server, login);
  await phone.screenshot({ path: `${RAW}/phone-shared.png` });
}

const png = (name: string) => `data:image/png;base64,${readFileSync(`${RAW}/${name}.png`).toString('base64')}`;
const icon = () =>
  `data:image/png;base64,${readFileSync(path.join(import.meta.dirname, '../../public/icon/128.png')).toString('base64')}`;

const STYLE = `
  * { box-sizing: border-box; margin: 0; }
  body { width: 1280px; height: 800px; overflow: hidden; color: #fff;
    font-family: 'Segoe UI', system-ui, -apple-system, sans-serif;
    background: radial-gradient(1100px 600px at 85% 0%, #1f3f7a 0%, transparent 60%),
      radial-gradient(900px 500px at 0% 100%, #16284a 0%, transparent 60%), #0b1220; }
  header { padding: 52px 64px 0; }
  h1 { font-size: 46px; font-weight: 700; letter-spacing: -0.5px; line-height: 1.1; }
  h1 em { font-style: normal; color: #8ab4ff; }
  header p { margin-top: 12px; font-size: 22px; color: #a9b4c7; }
  .stage { position: absolute; left: 64px; right: 64px; top: 190px; bottom: 0; }
  .window { position: absolute; inset: 0 0 -20px; border-radius: 12px 12px 0 0; overflow: hidden;
    background: #fff; box-shadow: 0 30px 80px rgba(0,0,0,.5); }
  .bar { height: 44px; background: #1c2333; display: flex; align-items: center; gap: 8px; padding: 0 14px; }
  .dot { width: 11px; height: 11px; border-radius: 50%; background: #3b4458; }
  .url { flex: 1; margin-left: 12px; height: 28px; border-radius: 14px; background: #283044; color: #c9d1e0;
    font-size: 14px; display: flex; align-items: center; padding: 0 14px; }
  .bar img { width: 24px; height: 24px; border-radius: 6px; outline: 2px solid #8ab4ff; outline-offset: 3px; margin: 0 4px; }
  .page { padding: 48px 64px; color: #1f2937; }
  .page .t { height: 26px; width: 46%; background: #d6dbe4; border-radius: 6px; margin-bottom: 26px; }
  .page .l { height: 12px; background: #e6e9ef; border-radius: 6px; margin-bottom: 14px; }
  .popup { position: absolute; right: 18px; top: 52px; width: 388px; border-radius: 10px; overflow: hidden;
    background: #fff; box-shadow: 0 16px 48px rgba(0,0,0,.35), 0 0 0 1px rgba(0,0,0,.08); }
  .popup img { display: block; width: 388px; }
  .cards { position: absolute; inset: 0 0 40px; display: flex; gap: 48px; align-items: flex-start; justify-content: center; }
  .card { padding: 18px 20px; border-radius: 14px; overflow: hidden; background: #fff; box-shadow: 0 30px 80px rgba(0,0,0,.5); }
  .card img { display: block; }
  .phone { border-radius: 36px; padding: 12px; background: #05070c; box-shadow: 0 30px 80px rgba(0,0,0,.6), 0 0 0 2px #2a3245; }
  .phone img { display: block; border-radius: 24px; }
  ul { list-style: none; padding: 0; display: grid; gap: 22px; width: 400px; margin-top: 30px; }
  li { font-size: 22px; color: #dfe6f3; line-height: 1.35; padding-left: 34px; position: relative; }
  li::before { content: ''; position: absolute; left: 0; top: 9px; width: 14px; height: 14px; border-radius: 50%;
    background: #8ab4ff; box-shadow: 0 0 0 5px rgba(138,180,255,.2); }
`;

const header = (title: string, sub: string) => `<header><h1>${title}</h1><p>${sub}</p></header>`;
const lines = (widths: number[]) => widths.map((w) => `<div class="l" style="width:${w}%"></div>`).join('');

/** A browser window on an article, with the popup open under the toolbar button. */
const inBrowser = (shot: string, url: string) => `
  <div class="stage"><div class="window">
    <div class="bar"><span class="dot"></span><span class="dot"></span><span class="dot"></span>
      <div class="url">${url}</div><img src="${icon()}"></div>
    <div class="page"><div class="t"></div>${lines([92, 88, 95, 70, 0, 90, 84, 93, 60, 0, 89, 94, 76])}</div>
    <div class="popup"><img src="${png(shot)}"></div>
  </div></div>`;

const SHOTS: { name: string; body: () => string }[] = [
  {
    name: '1-open-tabs',
    body: () =>
      header(
        'Sync your browsers, <em>end-to-end encrypted</em>',
        'Open tabs, history and bookmarks between Firefox and Chrome. The server only stores ciphertext.',
      ) + inBrowser('popup-open-tabs', 'example.com/articles/on-the-road'),
  },
  {
    name: '2-send',
    body: () =>
      header(
        'Send tabs and files <em>to your other devices</em>',
        'Encrypted receipts tell you when they were opened or saved.',
      ) + inBrowser('popup-shared', 'example.com/articles/on-the-road'),
  },
  {
    name: '3-pairing',
    body: () =>
      header(
        'Add a device <em>with a QR code</em>',
        'Scan it with the new browser, or sign in there with your passphrase.',
      ) +
      `<div class="stage"><div class="cards">
        <ul><li>Your passphrase never leaves your browser</li><li>The code works once and expires in two minutes</li><li>You confirm a matching number on both devices</li></ul>
        <div class="card"><img src="${png('pairing')}" style="width:400px"></div></div></div>`,
  },
  {
    name: '4-android',
    body: () =>
      header(
        'On your phone, <em>too</em>',
        'Works on Android browsers that support extensions — open tabs, sending tabs, and files.',
      ) +
      `<div class="stage"><div class="cards">
        <ul><li>See the tabs open on your computers</li><li>Send the tab you're reading to another device</li><li>Files sent to the phone wait under Shared until you save them</li></ul>
        <div class="phone"><img src="${png('phone-shared')}" style="width:300px; height:560px; object-fit:cover; object-position:top"></div></div></div>`,
  },
  {
    name: '5-self-host',
    body: () =>
      header(
        'Your own server, <em>or a hosted one</em>',
        'One small Rust server with a SQLite file. Docker and Unraid templates included.',
      ) +
      `<div class="stage"><div class="cards">
        <ul><li>It never sees your passphrase, URLs, titles or bookmarks</li><li>Choose what each device syncs</li><li>Open source: AGPL server and extension, Apache-2.0 protocol and crypto</li></ul>
        <div class="card"><img src="${png('settings')}" style="width:440px; height:580px; object-fit:cover; object-position:top"></div></div></div>`,
  },
];

const PROMO = () => `
  <style>${STYLE}
    body { width: 440px; height: 280px; }
    .promo { position: absolute; left: 28px; top: 44px; width: 250px; }
    .promo img { width: 64px; height: 64px; border-radius: 14px; }
    .promo h2 { font-size: 28px; line-height: 1.1; margin-top: 16px; }
    .promo p { font-size: 15px; color: #a9b4c7; margin-top: 10px; line-height: 1.35; }
    .peek { position: absolute; right: -60px; top: 30px; width: 220px; border-radius: 10px; overflow: hidden;
      transform: rotate(-4deg); box-shadow: 0 16px 40px rgba(0,0,0,.6); opacity: .9; }
    .peek img { display: block; width: 220px; }
  </style>
  <div class="peek"><img src="${png('popup-open-tabs')}"></div>
  <div class="promo"><img src="${icon()}"><h2>Universal Browser Sync</h2><p>End-to-end encrypted tabs, history and bookmarks for Firefox and Chrome</p></div>`;

test('store screenshots', async () => {
  test.setTimeout(180_000);
  mkdirSync(RAW, { recursive: true });
  mkdirSync(OUT, { recursive: true });
  const context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    colorScheme: 'light',
    reducedMotion: 'reduce',
    deviceScaleFactor: 2,
    args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
  });
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const ext = `chrome-extension://${new URL(worker.url()).host}`;
  const server = process.env.UBS_E2E_SERVER!;
  await captureRaw(context, ext, server, `alex-${Date.now()}@example.com`);
  await context.close();

  const browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  for (const shot of SHOTS) {
    await page.setContent(`<style>${STYLE}</style>${shot.body()}`);
    await page.screenshot({ path: `${OUT}/${shot.name}.png` });
  }
  await page.setViewportSize({ width: 440, height: 280 });
  await page.setContent(PROMO());
  await page.screenshot({ path: `${OUT}/promo-small-440x280.png` });
  await browser.close();
});
