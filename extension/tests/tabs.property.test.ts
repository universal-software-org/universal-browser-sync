// Property tests for open-tabs sync. A device publishes a snapshot of its windows; random tab
// changes, turning sharing on and off, and uploads that fail (before or after the server did
// them) are run against the real server. After one healthy sync another device must see exactly
// what this one has open (or nothing, when not sharing), and a sync after that uploads nothing.
// The snapshot itself must keep to the size limit and never include a private or unsafe tab.
//
// UBS_PROPERTY_RUNS sets how many cases run (default 20).
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import { loadTabs } from '@/background/browse';
import { type RawTab, TabsCollection, isSyncableUrl, snapshotWindows } from '@/collections/tabs';
import { SyncEngine } from '@/sync/engine';
import type { RecordApi } from '@/sync/engine';

import { addDevice, memoryCursors, memoryItem, signupDevice } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 20);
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

  type Fate = 'pass' | 'down' | 'lost';
  type Step = { do: 'tabs'; tabs: RawTab[] } | { do: 'share'; on: boolean } | { do: 'sync'; fate: Fate };
  const step: fc.Arbitrary<Step> = fc.oneof(
    fc.record({ do: fc.constant('tabs' as const), tabs: fc.array(rawTab, { maxLength: 6 }) }),
    fc.record({ do: fc.constant('share' as const), on: fc.boolean() }),
    fc.record({ do: fc.constant('sync' as const), fate: fc.constantFrom<Fate>('pass', 'pass', 'down', 'lost') }),
  );

  it('show another device what this one has open, however uploads fail', async () => {
    // Across all runs, so a generator that never reaches the hard cases can't pass.
    const reached = { shown: 0, hidden: 0, lost: 0 };
    await fc.assert(
      fc.asyncProperty(fc.array(step, { maxLength: 14 }), async (plan) => {
        const a = await signupDevice();
        const b = await addDevice(a);
        const state = { tabs: [] as RawTab[], shared: true };
        let fate: Fate = 'pass';
        const api: RecordApi = {
          getRecords: (c, q) => a.client.getRecords(c, q),
          uploadRecords: async (c, records, since) => {
            if (fate === 'down') throw new TypeError('Failed to fetch');
            const result = await a.client.uploadRecords(c, records, since);
            if (fate === 'lost') throw new TypeError('Failed to fetch');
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
        });
        const engine = new SyncEngine(api, a.key, memoryCursors(), {}, 'a');
        for (const s of plan) {
          if (s.do === 'tabs') state.tabs = s.tabs;
          else if (s.do === 'share') state.shared = s.on;
          else {
            fate = s.fate;
            if (fate === 'lost') reached.lost++;
            await engine.sync(collection).catch(() => {});
          }
        }
        fate = 'pass';
        await engine.sync(collection);

        const seen = (await loadTabs(b.client, b.key)).devices.filter((d) => d.deviceId === a.deviceId);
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
        // Settled: nothing more to say.
        expect(await collection.collectOutgoing()).toEqual([]);
      }),
      { numRuns: RUNS, seed: SEED ? Number(SEED) : undefined },
    );
    if (!SEED) {
      expect(reached.shown).toBeGreaterThan(0);
      expect(reached.hidden).toBeGreaterThan(0);
      expect(reached.lost).toBeGreaterThan(0);
    }
  }, 600_000);
});
