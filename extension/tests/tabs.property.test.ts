// Property tests for open-tabs sync. A device publishes a snapshot of its windows; random tab
// changes, turning sharing on and off, and uploads that fail (before or after the server did
// them) are run against the real server. After one healthy sync another device must see exactly
// what this one has open (or nothing, when not sharing), and a sync after that uploads nothing.
// The snapshot itself must keep to the size limit and never include a private or unsafe tab.
//
// UBS_PROPERTY_RUNS sets how many cases run (default 20).
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import { BrowseCache, loadTabs } from '@/background/browse';
import {
  MAX_CHANGES,
  type RawTab,
  type TabsChain,
  TabsCollection,
  isSyncableUrl,
  snapshotWindows,
} from '@/collections/tabs';
import { SyncEngine } from '@/sync/engine';
import type { RecordApi } from '@/sync/engine';

import { addDevice, chromeItem, memoryCursors, memoryItem, signupDevice } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 100);
const SEED = process.env.UBS_PROPERTY_SEED;

const rawTab: fc.Arbitrary<RawTab> = fc.record({
  windowId: fc.integer({ min: 1, max: 3 }),
  index: fc.nat({ max: 5 }),
  url: fc.oneof(
    fc.constantFrom(
      'https://a.example/',
      'http://b.example/x',
      'about:blank',
      'javascript:alert(1)',
      'file:///etc/passwd',
    ),
    fc.string({ maxLength: 40 }).map((s) => `https://${s}.example/`),
    fc.string({ maxLength: 3000 }).map((s) => `https://long.example/${s}`),
  ),
  title: fc.option(fc.string({ maxLength: 500 }), { nil: undefined }),
  favIconUrl: fc.option(fc.constantFrom('data:image/png;base64,AAAA', 'https://a.example/f.ico'), { nil: undefined }),
  pinned: fc.boolean(),
  incognito: fc.boolean(),
  lastAccessed: fc.option(fc.nat(), { nil: undefined }),
});

const MANY: RawTab[] = Array.from({ length: 30 }, (_, index) => ({
  windowId: 1 + (index % 3),
  index,
  url: `https://site-${index}.example/some/page`,
  title: `The title of page ${index}`,
  pinned: false,
  incognito: false,
}));

/** `tabs` with the one at `at` replaced, or closed. */
function edited(tabs: RawTab[], at: number, tab: RawTab | null): RawTab[] {
  const next = [...tabs];
  next.splice(at, 1, ...(tab ? [tab] : []));
  return next;
}

describe('tab snapshots, property tests', () => {
  it('keep to the size limit, and carry only safe tabs that are not private', () => {
    fc.assert(
      fc.property(fc.array(rawTab, { maxLength: 40 }), (tabs) => {
        const windows = snapshotWindows(tabs);
        expect(JSON.stringify(windows).length).toBeLessThanOrEqual(200 * 1024);
        for (const entry of windows.flat()) {
          expect(isSyncableUrl(entry.url)).toBe(true);
          expect(entry.title.length).toBeLessThanOrEqual(300);
          expect(entry.favIconUrl === undefined || /^https?:\/\//.test(entry.favIconUrl)).toBe(true);
        }
        // Small snapshots lose nothing that could have been shared.
        const eligible = tabs.filter((t) => !t.incognito && t.url && isSyncableUrl(t.url));
        expect(windows.flat()).toHaveLength(eligible.length);
        expect(snapshotWindows(tabs)).toEqual(windows);
      }),
      { numRuns: RUNS * 10, seed: SEED ? Number(SEED) : undefined },
    );
  });

  it('a snapshot over the size limit drops the tabs used longest ago and nothing else', () => {
    // Long addresses and titles, so that a few dozen tabs do not fit.
    const bigTab: fc.Arbitrary<RawTab> = fc.record({
      windowId: fc.integer({ min: 1, max: 3 }),
      index: fc.nat({ max: 80 }),
      url: fc
        .tuple(fc.uuid(), fc.integer({ min: 1500, max: 3900 }))
        .map(([id, n]) => `https://big.example/${id}/${'a'.repeat(n)}`),
      title: fc.string({ minLength: 250, maxLength: 500 }),
      pinned: fc.boolean(),
      incognito: fc.constant(false),
      lastAccessed: fc.nat({ max: 1000 }),
    });
    let evicted = 0;
    fc.assert(
      fc.property(fc.array(bigTab, { minLength: 40, maxLength: 90 }), (tabs) => {
        const kept = snapshotWindows(tabs).flat();
        expect(JSON.stringify(snapshotWindows(tabs)).length).toBeLessThanOrEqual(200 * 1024);
        const eligible = tabs.filter((t) => t.url && isSyncableUrl(t.url));
        expect(kept.length).toBeLessThanOrEqual(eligible.length);
        if (kept.length < eligible.length) evicted++;
        // What stayed is the more recently used: no dropped tab was used after a kept one.
        const keptUrls = new Set(kept.map((e) => e.url));
        const dropped = eligible.filter((t) => !keptUrls.has(t.url!));
        const keptTabs = eligible.filter((t) => keptUrls.has(t.url!));
        if (dropped.length > 0 && keptTabs.length > 0) {
          expect(Math.max(...dropped.map((t) => t.lastAccessed ?? 0))).toBeLessThanOrEqual(
            Math.min(...keptTabs.map((t) => t.lastAccessed ?? 0)),
          );
        }
      }),
      { numRuns: RUNS * 5, endOnFailure: true, seed: SEED ? Number(SEED) : undefined },
    );
    if (!SEED) expect(evicted, 'no case was over the size limit').toBeGreaterThan(0);
  });

  type Fate = 'pass' | 'down' | 'lost';
  /** `edit` changes one of many tabs, as people do; `restart` is the browser starting again, `look` the other device showing the tabs. */
  type Step =
    | { do: 'tabs'; tabs: RawTab[] }
    | { do: 'edit'; at: number; tab: RawTab | null }
    | { do: 'restart' }
    | { do: 'look' }
    | { do: 'share'; on: boolean }
    | { do: 'sync'; fate: Fate };
  const step: fc.Arbitrary<Step> = fc.oneof(
    fc.record({ do: fc.constant('tabs' as const), tabs: fc.array(rawTab, { maxLength: 6 }) }),
    {
      weight: 6,
      arbitrary: fc.record({
        do: fc.constant('edit' as const),
        at: fc.nat({ max: 40 }),
        tab: fc.option(rawTab, { nil: null }),
      }),
    },
    fc.record({ do: fc.constant('restart' as const) }),
    { weight: 2, arbitrary: fc.record({ do: fc.constant('look' as const) }) },
    { weight: 2, arbitrary: fc.record({ do: fc.constant('share' as const), on: fc.boolean() }) },
    {
      weight: 8,
      arbitrary: fc.record({
        do: fc.constant('sync' as const),
        fate: fc.constantFrom<Fate>('pass', 'pass', 'down', 'lost'),
      }),
    },
  );
  // What random plans rarely hold: sharing switched off and on again around a failed upload with
  // nothing in between, and one upload after another of an ordinary change.
  const toggled = fc.constantFrom<Fate>('down', 'lost').map((fate): Step[] => [
    { do: 'share', on: false },
    { do: 'sync', fate },
    { do: 'share', on: true },
  ]);
  const visited = fc
    .record({
      at: fc.nat({ max: 29 }),
      page: fc.nat({ max: 3 }),
      fate: fc.constantFrom<Fate>('pass', 'pass', 'pass', 'pass', 'down', 'lost'),
    })
    .map(({ at, page, fate }): Step[] => [
      { do: 'edit', at, tab: { ...MANY[at]!, url: `https://site-${at}.example/${page}` } },
      { do: 'sync', fate },
    ]);
  const plans = fc
    .array(
      fc.oneof(
        { weight: 6, arbitrary: step.map((s) => [s]) },
        { weight: 1, arbitrary: toggled },
        { weight: 12, arbitrary: visited },
      ),
      { maxLength: 24, size: 'max' },
    )
    .map((parts) => parts.flat());

  it('show another device what this one has open, however uploads fail', async () => {
    // Across all runs, so a generator that never reaches the hard cases can't pass.
    const reached = { shown: 0, hidden: 0, lost: 0, changes: 0, lostChanges: 0, merged: 0, lostMerged: 0 };
    await fc.assert(
      fc.asyncProperty(plans, fc.constantFrom(2, 5, MAX_CHANGES), async (plan, maxChanges) => {
        const a = await signupDevice();
        const b = await addDevice(a);
        const state = { tabs: MANY, shared: true };
        const reader = new BrowseCache();
        const chain = chromeItem<TabsChain | null>(null);
        let last = 0;
        let fate: Fate = 'pass';
        const api: RecordApi = {
          getRecords: (c, q) => a.client.getRecords(c, q),
          uploadRecords: async (c, records, since) => {
            if (fate === 'down') throw new TypeError('Failed to fetch');
            const change = records.length === 1 && records[0]!.id.includes('.');
            if (change) reached.changes++;
            const seq = change ? Number(records[0]!.id.split('.')[1]) : 0;
            const merged = seq === 1 && last > 0;
            if (merged) reached.merged++;
            const result = await a.client.uploadRecords(c, records, since);
            if (fate === 'lost') {
              if (change) reached.lostChanges++;
              if (merged) reached.lostMerged++;
              reached.lost++; // the server has it, and the device was told it failed
              throw new TypeError('Failed to fetch');
            }
            last = seq;
            return result;
          },
        };
        const collection = new TabsCollection({
          deviceId: a.deviceId,
          deviceName: 'Laptop',
          browser: 'firefox',
          readTabs: async () => state.tabs,
          get shared() {
            return state.shared;
          },
          lastUpload: memoryItem<string | null>(null),
          chain,
          changeRecords: memoryItem(0),
          maxChanges,
        });
        const engine = new SyncEngine(api, a.key, memoryCursors(), {}, 'a');
        for (const s of plan) {
          if (s.do === 'tabs') state.tabs = s.tabs;
          else if (s.do === 'restart') await chain.setValue(null);
          else if (s.do === 'edit') state.tabs = edited(state.tabs, s.at, s.tab);
          else if (s.do === 'share') state.shared = s.on;
          else if (s.do === 'look') await reader.tabs(b.client, b.key);
          else {
            fate = s.fate;
            await engine.sync(collection).catch(() => {});
          }
        }
        fate = 'pass';
        await engine.sync(collection);

        const seen = (await loadTabs(b.client, b.key)).view.devices.filter((d) => d.deviceId === a.deviceId);
        const open = state.tabs.filter((t) => !t.incognito);
        if (!state.shared) reached.hidden++;
        else if (open.length > 0) reached.shown++;
        if (!state.shared) expect(seen).toEqual([]);
        else if (open.length > 0) {
          expect(seen).toHaveLength(1);
          expect(seen[0]!.windows).toEqual(
            snapshotWindows(state.tabs).map((w) => w.map((t) => expect.objectContaining(t))),
          );
        }
        // Whoever read along only fetched what changed, and sees the same.
        const { loadedAt: _, ...all } = (await loadTabs(b.client, b.key)).view;
        expect(await reader.tabs(b.client, b.key)).toMatchObject(all);
        if (!state.shared) {
          const left = (await b.client.getRecords('tabs', { limit: 1000 })).records.filter((r) => !r.deleted);
          expect(left).toEqual([]);
        }
        // Settled: nothing more to say.
        expect(await collection.collectOutgoing()).toEqual([]);
      }),
      { numRuns: RUNS, seed: SEED ? Number(SEED) : undefined },
    );
    if (!SEED) {
      expect(reached.shown).toBeGreaterThan(0);
      expect(reached.hidden).toBeGreaterThan(0);
      expect(reached.lost).toBeGreaterThan(0);
      expect(reached.changes).toBeGreaterThan(0);
      expect(reached.lostChanges).toBeGreaterThan(0);
      expect(reached.merged).toBeGreaterThan(0);
      expect(reached.lostMerged).toBeGreaterThan(0);
    }
  }, 600_000);
});
