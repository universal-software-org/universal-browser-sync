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

const extensionPath = path.resolve(import.meta.dirname, '../.output/chrome-mv3-e2e');
const PASSPHRASE = 'correct horse battery staple';

function ubs(sessionFile: string, ...args: string[]): string {
  return execFileSync(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: sessionFile, UBS_PASSPHRASE: PASSPHRASE },
    encoding: 'utf8',
  });
}

let context: BrowserContext;

test.beforeAll(async () => {
  context = await chromium.launchPersistentContext('', {
    channel: 'chromium',
    args: [`--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`],
  });
});

test.afterAll(() => context?.close());

test('sign up in the browser and exchange tabs with a CLI device', async () => {
  const server = process.env.UBS_E2E_SERVER!;
  const login = `e2e-${Date.now()}@example.com`;
  const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent('serviceworker'));
  const extensionUrl = `chrome-extension://${new URL(worker.url()).host}`;

  // 1. Create the account in the options page (WASM Argon2id + key wrapping in the service worker).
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
});
