// Audits the rendered popup and settings page, screen by screen, in light and dark, at desktop width
// and on a 360px phone: text contrast (WCAG 2.1 AA), nothing wider than the screen, one-row popup
// header and tab bars, no room taken by empty messages, 44px touch targets on Android, and a name
// on every control. The data on screen is deliberately long and unbroken.
import { type BrowserContext, chromium, expect, type Page, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

import { repoRoot } from '../tests/dev-server';

declare const chrome: any;

const extensionPath = path.resolve(import.meta.dirname, '../.output/chrome-mv3-e2e');
/** A picture of every audited state, for looking over. */
const SHOTS = path.join(import.meta.dirname, '../test-results/ui-audit');
const PASSPHRASE = 'correct horse battery staple';
const LONG = 'SuperLongUnbreakableTitleWithoutSpacesOrHyphensToTestOverflow'.repeat(3);

function ubs(session: string, ...args: string[]) {
  return execFileSync(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: session, UBS_PASSPHRASE: PASSPHRASE },
    encoding: 'utf8',
  });
}

/** Runs in the page: everything wrong with what is on screen now. */
function findProblems(android: boolean): string[] {
  const problems: string[] = [];
  const all = [...document.body.querySelectorAll<HTMLElement>('*')];
  const visible = (el: Element) => {
    const r = el.getBoundingClientRect();
    return r.width > 1 && r.height > 1 && el.checkVisibility({ visibilityProperty: true });
  };
  const describe = (el: Element) =>
    `<${el.tagName.toLowerCase()} class="${el.getAttribute('class') ?? ''}"> "${(el.textContent ?? '').trim().slice(0, 40)}"`;

  // Contrast. Colours here are all rgb()/rgba(); backgrounds stack up to the page's own.
  type Rgba = [number, number, number, number];
  const parse = (value: string): Rgba => {
    const n = value.match(/[\d.]+/g)!.map(Number);
    return [n[0]!, n[1]!, n[2]!, n[3] ?? 1];
  };
  const over = (top: Rgba, under: Rgba): Rgba => [
    top[0] * top[3] + under[0] * (1 - top[3]),
    top[1] * top[3] + under[1] * (1 - top[3]),
    top[2] * top[3] + under[2] * (1 - top[3]),
    1,
  ];
  const background = (el: Element): Rgba => {
    const layers: Rgba[] = [];
    for (let e: Element | null = el; e; e = e.parentElement) layers.push(parse(getComputedStyle(e).backgroundColor));
    // An unpainted page shows the browser's canvas.
    const canvas: Rgba = matchMedia('(prefers-color-scheme: dark)').matches ? [18, 18, 18, 1] : [255, 255, 255, 1];
    return layers.reduceRight((under, layer) => over(layer, under), canvas);
  };
  const luminance = ([r, g, b]: Rgba) => {
    const [x, y, z] = [r, g, b].map((c) => {
      const s = c / 255;
      return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * x! + 0.7152 * y! + 0.0722 * z!;
  };
  const contrast = (el: Element, color: string, size: number, weight: number) => {
    const bg = background(el);
    const [hi, lo] = [luminance(over(parse(color), bg)), luminance(bg)].sort((a, b) => b - a);
    const ratio = (hi! + 0.05) / (lo! + 0.05);
    const needed = size >= 24 || (size >= 18.66 && weight >= 700) ? 3 : 4.5;
    if (ratio < needed) problems.push(`contrast ${ratio.toFixed(2)} < ${needed}: ${describe(el)}`);
  };
  for (const el of all) {
    if (!visible(el) || el.closest(':disabled, svg')) continue;
    const style = getComputedStyle(el);
    const size = parseFloat(style.fontSize);
    const weight = Number(style.fontWeight);
    if ([...el.childNodes].some((n) => n.nodeType === Node.TEXT_NODE && n.textContent!.trim())) {
      contrast(el, style.color, size, weight);
    }
    if (el instanceof HTMLInputElement && el.type !== 'checkbox' && el.type !== 'file') {
      if (el.value) contrast(el, style.color, size, weight);
      else if (el.placeholder) contrast(el, getComputedStyle(el, '::placeholder').color, size, weight);
    }
  }

  // Width. A box that clips with an ellipsis is meant to cut its content short.
  const width = document.documentElement.clientWidth;
  for (const el of [document.documentElement, document.body]) {
    if (el.scrollWidth > el.clientWidth) {
      problems.push(`horizontal overflow: ${el.tagName} ${el.scrollWidth} > ${el.clientWidth}`);
    }
  }
  const cutShort = (el: Element) => {
    for (let e: Element | null = el; e && e !== document.body; e = e.parentElement) {
      if (getComputedStyle(e).textOverflow === 'ellipsis') return true;
    }
    return false;
  };
  for (const el of all) {
    if (!visible(el) || el.closest('svg')) continue;
    const right = el.getBoundingClientRect().right;
    if (right > width + 0.5 && !cutShort(el)) problems.push(`past the right edge (${right}): ${describe(el)}`);
    // A field scrolls its own text.
    const scrolls = el instanceof HTMLInputElement || el instanceof HTMLSelectElement;
    const style = getComputedStyle(el);
    if (!scrolls && el.scrollWidth > el.clientWidth + 1 && el.clientWidth > 0 && style.textOverflow !== 'ellipsis') {
      if (style.overflowX !== 'visible') problems.push(`content clipped: ${describe(el)}`);
    }
  }

  // One row.
  const header = document.querySelector('.popup-header');
  if (header) {
    const middle = (el: Element) => el.getBoundingClientRect().top + el.getBoundingClientRect().height / 2;
    const title = header.querySelector('h1')!;
    const action = header.querySelector('button')!;
    if (Math.abs(middle(title) - middle(action)) > 4 || title.getBoundingClientRect().height > 30) {
      problems.push('popup header wraps');
    }
  }
  for (const list of document.querySelectorAll('[role=tablist]')) {
    if (!visible(list)) continue;
    const tops = new Set([...list.children].map((c) => Math.round(c.getBoundingClientRect().top)));
    if (tops.size > 1) problems.push(`tab bar wraps: ${describe(list)}`);
  }

  // Empty messages.
  for (const el of document.querySelectorAll<HTMLElement>('.error')) {
    if (el.textContent!.trim() || !el.checkVisibility()) continue;
    if (getComputedStyle(el).position !== 'absolute' && el.getBoundingClientRect().height > 0) {
      problems.push('an empty .error takes room');
    }
  }

  // Controls: a name, and on Android a 44px target.
  for (const el of document.querySelectorAll<HTMLElement>('button, a[href], input, select, summary')) {
    if (!visible(el)) continue;
    const labels = 'labels' in el ? [...((el as HTMLInputElement).labels ?? [])] : [];
    const name = [
      el.getAttribute('aria-label'),
      ...labels.map((l) => l.textContent),
      el instanceof HTMLInputElement ? '' : el.textContent,
      el.title,
    ].some((n) => n?.trim());
    if (!name) problems.push(`no accessible name: ${el.outerHTML.slice(0, 120)}`);
    if (!android) continue;
    // A checkbox is tapped anywhere on its label.
    const target = el instanceof HTMLInputElement && el.type === 'checkbox' ? (labels[0] ?? el) : el;
    const { height } = target.getBoundingClientRect();
    if (height < 43.5) problems.push(`touch target ${height.toFixed(1)}px: ${describe(target)}`);
  }
  return problems;
}

const found: string[] = [];

/** Audits the page as it stands, in both colour schemes, at desktop width and as a 360px phone. */
async function audit(page: Page, name: string) {
  const popup = page.url().includes('popup.html');
  for (const android of [false, true]) {
    await page.setViewportSize({ width: android ? 360 : popup ? 388 : 1000, height: android ? 780 : 800 });
    await page.evaluate((on) => document.documentElement.classList.toggle('android', on), android);
    for (const colorScheme of ['light', 'dark'] as const) {
      // Without motion, so no colour is caught half way through a transition.
      await page.emulateMedia({ colorScheme, reducedMotion: 'reduce' });
      await page.mouse.move(0, 0);
      await page.waitForTimeout(200);
      const where = `${name} [${android ? 'android 360' : 'desktop'}, ${colorScheme}]`;
      for (const problem of await page.evaluate(findProblems, android)) found.push(`${where}: ${problem}`);
      await page.screenshot({
        path: `${SHOTS}/${name}-${android ? 'android' : 'desktop'}-${colorScheme}.png`,
        fullPage: true,
      });
    }
  }
}

async function launch(): Promise<{ context: BrowserContext; ext: string }> {
  const context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
  });
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  return { context, ext: `chrome-extension://${new URL(worker.url()).host}` };
}

/** Two CLI devices and data with long names in every list. */
function seed(server: string, login: string): { phone: string } {
  const dir = mkdtempSync(path.join(tmpdir(), 'ubs-audit-'));
  const phone = path.join(dir, 'phone.json');
  ubs(phone, 'login', '--server', server, '--login', login);
  ubs(phone, 'receive-files', 'true');
  const id = ubs(phone, 'device-id').trim();
  const tab = (url: string, title: string) => ({ url, title, pinned: false });
  const windows = [[tab(`https://example.org/${LONG}`, LONG), tab('https://example.org/short', 'Short')]];
  const tabs = { deviceId: id, deviceName: LONG.slice(0, 64), browser: 'firefox', updated: Date.now(), windows };
  ubs(phone, 'put', 'tabs', id, JSON.stringify(tabs), '--raw-id');
  const bookmark = (guid: string, record: object) =>
    ubs(phone, 'put', 'bookmarks', guid, JSON.stringify(record), '--raw-id');
  bookmark('cliFolder001', { type: 'folder', parentId: 'toolbar', title: LONG, children: ['cliInner0001'] });
  bookmark('cliInner0001', { type: 'bookmark', parentId: 'cliFolder001', title: LONG, url: 'https://example.org/in' });
  bookmark('cliLoose0001', { type: 'bookmark', parentId: 'toolbar', title: LONG, url: 'https://example.org/loose' });
  const url = `https://${'long-host-name.'.repeat(4)}example.org/`;
  ubs(phone, 'put', 'history', url, JSON.stringify({ url, title: LONG, visits: [Date.now() - 60_000] }));
  return { phone };
}

/** A Shared list in every state, with one received file waiting to be saved. */
async function fillShared(page: Page) {
  await page.evaluate(async (long) => {
    const db: IDBDatabase = await new Promise((resolve, reject) => {
      const r = indexedDB.open('ubs-files');
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(r.error);
    });
    const tx = db.transaction('inbox', 'readwrite');
    tx.objectStore('inbox').put(new Blob(['sample']), ['waiting', 0]);
    await new Promise((resolve) => (tx.oncomplete = resolve));
    const at = Date.now();
    const entry = (x: object) => ({ deviceId: 'd', deviceName: long.slice(0, 64), at, changed: at, ...x });
    await chrome.storage.session.set({
      shareHistory: [
        entry({
          id: 'waiting',
          direction: 'received',
          kind: 'file',
          title: `${long}.pdf`,
          size: 6,
          chunks: 1,
          status: 'received',
        }),
        entry({ id: 'failed', direction: 'sent', kind: 'file', title: long, size: 9, status: 'failed', error: long }),
        entry({
          id: 'opened',
          direction: 'sent',
          kind: 'tab',
          title: long,
          url: 'https://example.org/',
          status: 'opened',
        }),
      ],
    });
  }, LONG);
}

test('the popup and settings pass the UI audit on every screen', async () => {
  test.setTimeout(240_000);
  mkdirSync(SHOTS, { recursive: true });
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-audit-${'very-long-login-'.repeat(2)}${Date.now()}@example.com`;
  const { context, ext } = await launch();
  try {
    const popup = await context.newPage();
    await popup.goto(`${ext}/popup.html`);
    await expect(popup.getByRole('button', { name: 'Sign in or create account' })).toBeVisible();
    await audit(popup, 'popup-signed-out');

    const options = await context.newPage();
    await options.goto(`${ext}/options.html`);
    await expect(options.getByRole('heading', { name: 'Set up sync' })).toBeVisible();
    await audit(options, 'sign-in');
    await options.getByRole('button', { name: 'Pair with a device' }).click();
    await audit(options, 'pair');
    await options.getByRole('button', { name: 'Use recovery key' }).click();
    await audit(options, 'recover');
    await options.getByRole('button', { name: 'Sign in with passphrase' }).click();
    await options.getByRole('tab', { name: 'Create account' }).click();
    await options.getByLabel('Server').fill(server);
    await options.getByLabel('Login (email or username)').fill(login);
    await options.getByLabel('Passphrase', { exact: true }).fill(PASSPHRASE);
    await options.getByLabel('Confirm passphrase').fill(PASSPHRASE);
    await options.getByLabel('Name for this device').fill('Audit Chromium');
    await audit(options, 'sign-up');
    await options.getByRole('button', { name: 'Create account' }).click();
    await expect(options.locator('.recovery')).toBeVisible({ timeout: 30_000 });
    await audit(options, 'recovery-key');
    await options.getByRole('button', { name: 'I saved it' }).click();
    for (const name of ['Open tabs', 'History (last 90 days)', 'Bookmarks']) await options.getByLabel(name).check();

    const { phone } = seed(server, login);
    // As long a device name as the field takes.
    const deviceId = ubs(phone, 'device-id').trim();
    await options.evaluate((message) => chrome.runtime.sendMessage(message), {
      type: 'renameDevice',
      deviceId,
      name: LONG.slice(0, 64),
    });
    await options.reload();
    await expect(options.getByRole('tab', { name: 'Shared' })).toBeVisible({ timeout: 15_000 });
    await fillShared(options);
    await expect(options.getByRole('tab', { name: 'Shared 1 waiting' })).toBeVisible();
    await expect(options.getByRole('button', { name: /^Remove / })).toBeVisible();
    await audit(options, 'sync');
    await options
      .getByRole('button', { name: /^Rename / })
      .first()
      .click();
    await options.getByRole('button', { name: /^Remove / }).click();
    await audit(options, 'sync-confirming');
    await options.getByRole('button', { name: 'Cancel' }).first().click();
    await options.getByRole('button', { name: 'Cancel' }).click();
    await options.getByRole('button', { name: 'Pair a new device' }).click();
    await expect(options.locator('.qr svg')).toBeVisible();
    await audit(options, 'sync-pairing');
    await options.getByRole('button', { name: 'Cancel' }).click();

    await options.getByRole('tab', { name: 'Shared' }).click();
    await expect(options.getByRole('link', { name: 'Save' })).toBeVisible();
    await options.locator('input[type=file]').setInputFiles({
      name: `${LONG}.bin`,
      mimeType: 'application/octet-stream',
      buffer: Buffer.from('x'),
    });
    await audit(options, 'shared');

    await options.getByRole('tab', { name: 'Browse' }).click();
    await expect(options.locator('summary', { hasText: 'Super' })).toBeVisible({ timeout: 15_000 });
    await audit(options, 'browse-tabs');
    await options.getByRole('tab', { name: 'History' }).click();
    await expect(options.locator('.history li').first()).toBeVisible({ timeout: 15_000 });
    await audit(options, 'browse-history');
    await options.getByRole('tab', { name: 'Bookmarks' }).click();
    await options.locator('summary', { hasText: 'Super' }).filter({ visible: true }).click();
    await audit(options, 'browse-bookmarks');

    await options.getByRole('tab', { name: 'Account' }).click();
    await expect(options.getByText(/^Storage: /)).toBeVisible({ timeout: 15_000 });
    await options.getByText('Change passphrase', { exact: true }).first().click();
    await options.getByText('Delete account', { exact: true }).first().click();
    await options.getByRole('button', { name: 'Sign out of this device' }).click();
    await audit(options, 'account');
    await options.getByRole('button', { name: 'Cancel' }).click();

    // The popup, with a web page in front so that it offers to send it.
    const front = await context.newPage();
    await front.goto(`${server}/v1/collections?${LONG}`);
    await popup.reload();
    await expect(popup.getByRole('heading', { name: 'Send this tab to' })).toBeVisible({ timeout: 15_000 });
    await popup.getByRole('button', { name: 'Sync now' }).click();
    await expect(popup.getByText('Synced just now')).toBeVisible({ timeout: 15_000 });
    await expect(popup.locator('summary', { hasText: 'Super' })).toBeVisible({ timeout: 15_000 });
    await audit(popup, 'popup-tabs');
    await popup.getByRole('tab', { name: 'History' }).click();
    await expect(popup.locator('.history li').first()).toBeVisible({ timeout: 15_000 });
    await audit(popup, 'popup-history');
    await popup.getByRole('tab', { name: 'Bookmarks' }).click();
    await expect(popup.locator('summary', { hasText: 'Super' }).filter({ visible: true })).toBeVisible();
    await audit(popup, 'popup-bookmarks');
    await popup.getByRole('tab', { name: 'Shared' }).click();
    await expect(popup.getByRole('link', { name: 'Save' })).toBeVisible();
    await audit(popup, 'popup-shared');

    await popup.getByRole('button', { name: 'Lock' }).click();
    await expect(popup.getByRole('heading', { name: 'Sync is locked' })).toBeVisible();
    await audit(popup, 'popup-locked');
    await options.reload();
    await options.getByRole('tab', { name: 'Sync' }).click();
    await expect(options.getByText('Locked — unlock from the toolbar button.')).toBeVisible();
    await audit(options, 'locked-sync');
    await options.getByRole('tab', { name: 'Browse' }).click();
    await audit(options, 'locked-browse');
    await options.getByRole('tab', { name: 'Account' }).click();
    await audit(options, 'locked-account');
  } finally {
    await context.close();
  }
  expect(found).toEqual([]);
});
