// What both browsers' traffic measurements share: the phases, the second device (the `ubs`
// CLI) and the local site that is browsed. Only the browser talks through the counting
// proxy. No thresholds: it measures.
import { expect, test } from '@playwright/test';
import { execFile } from 'node:child_process';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { promisify } from 'node:util';

import { repoRoot } from '../../tests/dev-server';
import { startProxy } from './proxy';

export const PASSPHRASE = 'correct horse battery staple';

/** The extension API inside `page.evaluate` on an extension page. */
declare const chrome: {
  tabs: {
    query(query: object): Promise<Array<{ id?: number; url?: string }>>;
    getCurrent(): Promise<{ id: number }>;
    remove(ids: number | number[]): Promise<void>;
  };
  history: { search(query: { text: string; startTime: number }): Promise<Array<{ url?: string }>> };
};

/** Runs on an extension page: closes every tab but the web pages, this one last. Returns how many web pages are left. */
export async function closeExtensionTabs(): Promise<number> {
  const own = (await chrome.tabs.getCurrent()).id;
  const tabs = await chrome.tabs.query({});
  const web = tabs.filter((t) => t.url?.startsWith('http'));
  await chrome.tabs.remove(tabs.filter((t) => !t.url?.startsWith('http') && t.id !== own).map((t) => t.id!));
  setTimeout(() => void chrome.tabs.remove(own), 100);
  return web.length;
}

/** Runs on an extension page: how many of `urls` are in the browser's history. */
export async function countInHistory(urls: string[]): Promise<number> {
  const found = await Promise.all(urls.map((url) => chrome.history.search({ text: url, startTime: 0 })));
  return found.filter((hits, i) => hits.some((h) => h.url === urls[i])).length;
}

export interface Tab {
  goto(url: string): Promise<unknown>;
}

export interface Driver {
  /** Creates an account with Open tabs, History and Bookmarks on; the options page stays open. */
  signUp(server: string, login: string): Promise<void>;
  openTab(url: string): Promise<Tab>;
  /** Leaves only web pages open, as an open extension page keeps the background alive. Returns how many. */
  closeExtensionPages(): Promise<number>;
  /** Opens an extension page, which wakes the background, and looks in the browser's history. */
  countInHistory(urls: string[]): Promise<number>;
  close(): Promise<void>;
}

const env = (name: string, fallback: number) => Number(process.env[name] || fallback);

async function ubs(sessionFile: string, ...args: string[]): Promise<string> {
  // Not the sync variant: the proxy runs in this process and must keep forwarding.
  const { stdout } = await promisify(execFile)(path.join(repoRoot, 'target/release/ubs'), args, {
    env: { ...process.env, UBS_SESSION_FILE: sessionFile, UBS_PASSPHRASE: PASSPHRASE },
  });
  return stdout;
}

/** The browsed site: URLs of about 75 characters, titles of about 50. */
async function startSite() {
  const requested = new Map<string, number>();
  const server = createServer((req, res) => {
    requested.set(req.url!, Date.now());
    const n = /(\d+)$/.exec(req.url!)?.[1] ?? '0000';
    res.writeHead(200, { 'content-type': 'text/html' });
    res.end(`<!doctype html><title>How the quiet library reopened in winter ${n}</title><p>${n}</p>`);
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return {
    url: (n: number) => `${origin}/news/2026/how-the-quiet-library-reopened/${String(n).padStart(4, '0')}`,
    requestedAt: (url: string) => requested.get(new URL(url).pathname),
    close: () => {
      server.closeAllConnections();
      server.close();
    },
  };
}

type Phase = 'idle' | 'browse' | 'peer' | 'sendtab';

export function measureTraffic(browser: 'chromium' | 'firefox', driver: () => Promise<Driver>): void {
  test.describe.configure({ mode: 'parallel' });
  const settle = env('UBS_TRAFFIC_SETTLE_SECS', 45);
  const idle = env('UBS_TRAFFIC_IDLE_SECS', 660);
  const tabCount = env('UBS_TRAFFIC_TABS', 1);
  const navigations = env('UBS_TRAFFIC_NAVIGATIONS', 10);
  const seconds = (s: number) => sleep(s * 1000);

  for (const phase of ['idle', 'browse', 'peer', 'sendtab'] satisfies Phase[]) {
    test(`${browser} ${phase}`, async () => {
      test.setTimeout((settle + idle + navigations * 60 + tabCount * 5 + 600) * 1000);
      const server = process.env.UBS_E2E_SERVER!;
      const proxy = await startProxy(server);
      const site = await startSite();
      const device = await driver();
      try {
        const login = `traffic-${browser}-${phase}-${Date.now()}@example.com`;
        await device.signUp(proxy.url, login);
        const tabsOpen = phase === 'browse' ? tabCount : 1;
        const tabs: Tab[] = [];
        for (let i = 0; i < tabsOpen; i++) tabs.push(await device.openTab(site.url(i)));
        // The second device signs in to the server itself, so it is not counted.
        const session = path.join(mkdtempSync(path.join(tmpdir(), 'ubs-traffic-')), 'session.json');
        await ubs(session, 'login', '--server', server, '--login', login);
        expect(await device.closeExtensionPages()).toBe(tabsOpen);
        await seconds(phase === 'sendtab' ? Math.max(settle, 60) : settle);

        const notes: Record<string, number | string> = {};
        proxy.recorder.phase(phase);
        let after = async () => {};
        if (phase === 'idle') {
          await seconds(idle);
        } else if (phase === 'browse') {
          const visited: string[] = [];
          for (let i = 0; i < navigations; i++) {
            const url = site.url(1000 + i);
            visited.push(url);
            await tabs[i % tabs.length]!.goto(url);
            await seconds(45);
          }
          after = async () => {
            // Proof the extension did its work: what reached the server.
            const history = await ubs(session, 'get', 'history');
            notes.uploaded = `${visited.filter((url) => history.includes(url)).length}/${navigations} visits`;
          };
        } else if (phase === 'peer') {
          const sent: string[] = [];
          for (let i = 0; i < 5; i++) {
            const url = site.url(2000 + i);
            sent.push(url);
            const record = { url, title: `How the quiet library reopened in winter ${2000 + i}`, visits: [Date.now()] };
            await ubs(session, 'put', 'history', url, JSON.stringify(record));
            await seconds(20);
          }
          after = async () => {
            // Opening a page wakes the background, so this is not what arrived during the phase:
            // the requests and bytes above are.
            notes.history = `${await device.countInHistory(sent)}/5 records once a page was opened`;
          };
        } else {
          const id = (await ubs(session, 'devices'))
            .split('\n')
            .find((line) => line.includes('Traffic '))!
            .trim()
            .split(/\s+/)[0]!;
          const url = site.url(3000);
          const sentAt = Date.now();
          await ubs(session, 'send-tab', id, url, '--title', 'Sent from the CLI');
          while (!site.requestedAt(url) && Date.now() - sentAt < 330_000) await sleep(100);
          const openedAt = site.requestedAt(url);
          notes.opened = openedAt ? `${((openedAt - sentAt) / 1000).toFixed(2)} s` : 'not within 330 s';
          // The receipt it sends back.
          await seconds(5);
        }
        // Ends the phase before anything that would wake the background.
        proxy.recorder.phase('after');
        const summary = proxy.recorder.summary(phase);
        await after();

        const result = { browser, phase, tabs: tabsOpen, notes, summary };
        const dir = path.resolve(import.meta.dirname, '../../test-results/traffic');
        mkdirSync(dir, { recursive: true });
        const name = `${browser}-${phase}${phase === 'browse' ? `-${tabsOpen}tabs` : ''}.json`;
        const { requests, frames, connections } = proxy.recorder;
        writeFileSync(path.join(dir, name), JSON.stringify({ ...result, requests, frames, connections }, null, 1));
        await test.info().attach('traffic', { body: JSON.stringify(result), contentType: 'application/json' });
      } finally {
        await device.close();
        await proxy.stop();
        site.close();
      }
    });
  }
}
