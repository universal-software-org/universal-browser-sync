import { describe, expect, it } from 'vitest';

import { BrowseCache, loadTabs } from '@/background/browse';
import {
  type RawTab,
  type TabsChain,
  TabsCollection,
  type TabsRecord,
  parseTabsRecord,
  snapshotWindows,
} from '@/collections/tabs';
import { SyncEngine } from '@/sync/engine';

import { addDevice, chromeItem, memoryCursors, memoryItem, signupDevice } from './helpers';

function tab(p: Partial<RawTab> & { url: string }): RawTab {
  return { windowId: 1, index: 0, title: p.url, pinned: false, incognito: false, ...p };
}

describe('snapshotWindows', () => {
  it('keeps only non-private web tabs, grouped by window in tab order', () => {
    const windows = snapshotWindows([
      tab({ windowId: 2, index: 1, url: 'https://b.example/2' }),
      tab({ windowId: 1, index: 0, url: 'https://a.example/', title: 'A', pinned: true }),
      tab({ windowId: 2, index: 0, url: 'http://b.example/1' }),
      tab({ windowId: 1, index: 1, url: 'about:config' }),
      tab({ windowId: 1, index: 2, url: 'chrome://settings' }),
      tab({ windowId: 1, index: 3, url: 'javascript:alert(1)' }),
      tab({ windowId: 3, index: 0, url: 'https://private.example/', incognito: true }),
    ]);
    expect(windows).toEqual([
      [{ url: 'https://a.example/', title: 'A', pinned: true }],
      [
        { url: 'http://b.example/1', title: 'http://b.example/1', pinned: false },
        { url: 'https://b.example/2', title: 'https://b.example/2', pinned: false },
      ],
    ]);
  });

  it('drops data: favicons and truncates long titles', () => {
    const [[entry]] = snapshotWindows([
      tab({ url: 'https://a.example/', favIconUrl: 'data:image/png;base64,AAAA', title: 'x'.repeat(1000) }),
    ]) as unknown as [[{ favIconUrl?: string; title: string }]];
    expect(entry.favIconUrl).toBeUndefined();
    expect(entry.title).toHaveLength(300);
  });

  it('drops the least recently used tabs to stay under the size limit', () => {
    const tabs = Array.from({ length: 3000 }, (_, i) =>
      tab({ index: i, url: `https://example.com/${i}/${'p'.repeat(100)}`, lastAccessed: i }),
    );
    const kept = snapshotWindows(tabs).flat();
    expect(JSON.stringify(kept).length).toBeLessThanOrEqual(200 * 1024);
    expect(kept.length).toBeGreaterThan(500);
    expect(kept.at(-1)!.url).toContain('/2999/'); // most recent survives
    expect(kept[0]!.url).not.toContain('/0/'); // oldest went first
  });
});

describe('parseTabsRecord', () => {
  const valid: TabsRecord = {
    deviceId: 'dev',
    deviceName: 'Laptop',
    browser: 'firefox',
    updated: 1,
    windows: [[{ url: 'https://ok.example/', title: 'ok', pinned: false }]],
  };

  it('accepts a well-formed record', () => {
    expect(parseTabsRecord(valid, 'dev')).toEqual(valid);
  });

  it('rejects a time that is not a number of milliseconds (JSON reads 1e999 as Infinity)', () => {
    for (const updated of [JSON.parse('1e999'), JSON.parse('-1e999')]) {
      expect(parseTabsRecord({ ...valid, updated }, 'dev')).toBeNull();
    }
  });

  it('keeps a missing title, which is the URL, within the title limit', () => {
    const url = `https://ok.example/${'a'.repeat(3000)}`;
    const r = parseTabsRecord({ ...valid, windows: [[{ url }]] }, 'dev');
    expect(r?.windows[0]?.[0]?.title).toHaveLength(300);
  });

  it('drops a favicon that no device would have written, as long as the limit', () => {
    const tab = (favIconUrl: string) => ({ url: 'https://ok.example/', title: 'ok', favIconUrl });
    const long = `https://icons.example/${'a'.repeat(600)}`;
    const r = parseTabsRecord({ ...valid, windows: [[tab(long), tab('https://icons.example/f.ico')]] }, 'dev');
    expect(r?.windows[0]?.[0]).not.toHaveProperty('favIconUrl');
    expect(r?.windows[0]?.[1]?.favIconUrl).toBe('https://icons.example/f.ico');
  });

  it('rejects a record stored under another device ID', () => {
    expect(parseTabsRecord(valid, 'other')).toBeNull();
  });

  it('strips unsafe URLs and unknown fields', () => {
    const hostile = {
      ...valid,
      extra: 'x',
      windows: [
        [
          { url: 'javascript:alert(1)', title: 'x' },
          { url: 'https://ok.example/', title: 'ok', onclick: 'x' },
        ],
        'junk',
      ],
    };
    expect(parseTabsRecord(hostile, 'dev')).toEqual(valid);
  });

  it('rejects non-objects', () => {
    expect(parseTabsRecord('nope', 'dev')).toBeNull();
    expect(parseTabsRecord(null, 'dev')).toBeNull();
  });
});

describe('TabsCollection', () => {
  function collection(tabs: RawTab[], deviceId = 'me') {
    const state = { tabs, shared: true, now: 1234 };
    const c = new TabsCollection({
      deviceId,
      deviceName: `${deviceId}'s browser`,
      browser: 'firefox',
      readTabs: async () => state.tabs,
      get shared() {
        return state.shared;
      },
      lastUpload: memoryItem<string | null>(null),
      chain: chromeItem<TabsChain | null>(null),
      changeRecords: memoryItem(0),
      now: () => state.now,
    });
    return { c, state };
  }

  it('uploads only when the snapshot changes', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    const first = await c.collectOutgoing();
    expect(first).toHaveLength(1);
    expect(first[0]).toMatchObject({ id: 'me', ttlSecs: 21 * 24 * 3600 });
    await c.onUploaded();
    expect(await c.collectOutgoing()).toEqual([]);

    state.tabs = [...state.tabs, tab({ index: 1, url: 'https://b.example/' })];
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('uploads the same tabs again before the snapshot on the server expires', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    await c.collectOutgoing();
    await c.onUploaded();
    const DAY = 24 * 3600 * 1000;
    let uploads = 0;
    for (let day = 1; day <= 42; day++) {
      state.now = 1234 + day * DAY;
      const again = await c.collectOutgoing();
      await c.onUploaded();
      uploads += again.length;
      if (day === 20) expect(uploads).toBeGreaterThan(0);
    }
    expect(uploads).toBeLessThanOrEqual(6);
  });

  it('keeps the last snapshot while no browser window is open', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    await c.collectOutgoing();
    await c.onUploaded();

    // Only an installed web app is left, or only a private window.
    state.tabs = [];
    expect(await c.collectOutgoing()).toEqual([]);
    state.tabs = [tab({ url: 'https://private.example/', incognito: true })];
    expect(await c.collectOutgoing()).toEqual([]);
  });

  it('uploads the unchanged snapshot again after the server lost it', async () => {
    const { c } = collection([tab({ url: 'https://a.example/' })]);
    await c.collectOutgoing();
    await c.onUploaded();
    expect(await c.collectOutgoing()).toEqual([]);
    await c.forgetRemote();
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('deletes its snapshot once when no longer shared', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    state.shared = false;
    expect(await c.collectOutgoing()).toEqual([]); // never uploaded

    state.shared = true;
    await c.collectOutgoing();
    await c.onUploaded();
    state.shared = false;
    const deletion = await c.collectOutgoing();
    expect(deletion).toEqual([{ id: 'me', data: null }]);
    await c.onUploaded();
    expect(await c.collectOutgoing()).toEqual([]);

    state.shared = true;
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('uploads again after sharing resumes, when the answer to its deletion was lost', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    await c.collectOutgoing();
    await c.onUploaded();
    state.shared = false;
    // The deletion reached the server; the device never heard, so it never called onUploaded.
    expect(await c.collectOutgoing()).toEqual([{ id: 'me', data: null }]);
    // It tries again while not shared.
    expect(await c.collectOutgoing()).toEqual([{ id: 'me', data: null }]);
    state.shared = true;
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('builds no change on a snapshot that a deletion with a lost answer removed', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    await c.collectOutgoing();
    await c.onUploaded();
    state.shared = false;
    await c.collectOutgoing(); // reached the server; onUploaded never ran
    state.shared = true;
    expect((await c.collectOutgoing())[0]!.id).toBe('me');
  });

  it('uploads again when tabs return to what was last confirmed after an upload whose answer was lost', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    await c.collectOutgoing();
    await c.onUploaded();
    state.tabs = [tab({ url: 'https://b.example/' })];
    expect(await c.collectOutgoing()).toHaveLength(1); // reached the server; onUploaded never ran
    // The tabs go back to the snapshot the device last heard the server took, which is no longer
    // the one it holds.
    state.tabs = [tab({ url: 'https://a.example/' })];
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('builds no change on a snapshot that one with a lost answer may have replaced', async () => {
    const many = Array.from({ length: 20 }, (_, i) => tab({ index: i, url: `https://a-${i}.example/` }));
    const { c, state } = collection(many);
    await c.collectOutgoing();
    await c.onUploaded();
    state.tabs = many.map((t) => ({ ...t, url: `${t.url}elsewhere` }));
    expect((await c.collectOutgoing())[0]!.id).toBe('me'); // reached the server; onUploaded never ran
    state.tabs = many.slice(1);
    expect((await c.collectOutgoing())[0]!.id).toBe('me');
  });

  it('deletes its snapshot when sharing stops after an upload whose answer was lost', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    expect(await c.collectOutgoing()).toHaveLength(1); // reached the server; onUploaded never ran
    state.shared = false;
    expect(await c.collectOutgoing()).toEqual([{ id: 'me', data: null }]);
  });

  it('shows one device’s tabs on another through the real server', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const devA = collection([tab({ url: 'https://news.example/', title: 'News' })], a.deviceId);
    const engineA = new SyncEngine(a.client, a.key, memoryCursors(), {}, 'a');

    await engineA.sync(devA.c);
    // B fetches without syncing tabs itself.
    expect((await loadTabs(b.client, b.key)).view.devices).toEqual([
      expect.objectContaining({ deviceId: a.deviceId, windows: [[expect.objectContaining({ title: 'News' })]] }),
    ]);

    devA.state.tabs = [tab({ url: 'about:newtab' })];
    await engineA.sync(devA.c);
    expect((await loadTabs(b.client, b.key)).view.devices).toEqual([
      expect.objectContaining({ deviceId: a.deviceId, windows: [] }),
    ]);

    // Turning tabs off on A removes its snapshot from the server.
    devA.state.shared = false;
    await engineA.sync(devA.c);
    expect((await loadTabs(b.client, b.key)).view.devices).toEqual([]);
  });

  it('merges the changes after 64 of them, while few tabs of many have changed', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const many = Array.from({ length: 100 }, (_, i) =>
      tab({ index: i, url: `https://site-${i}.example/`, title: `A page of site ${i}` }),
    );
    const { c, state } = collection(many, a.deviceId);
    const sent: Array<{ id: string; size: number }> = [];
    const engine = new SyncEngine(
      {
        getRecords: a.client.getRecords.bind(a.client),
        uploadRecords: (...args: Parameters<typeof a.client.uploadRecords>) => {
          sent.push(...args[1].map((r) => ({ id: r.id, size: r.payload.length })));
          return a.client.uploadRecords(...args);
        },
      },
      a.key,
      memoryCursors(),
      {},
      'a',
    );
    const reader = new BrowseCache();
    await engine.sync(c);
    for (let n = 1; n <= 200; n++) {
      // One tab is browsed in, then another.
      const at = 40 + Math.floor(n / 80);
      state.tabs = state.tabs.with(at, tab({ index: at, url: `https://site-${at}.example/page/${n}` }));
      await engine.sync(c);
      if (n % 64 < 3 || n % 31 === 0) {
        for (const view of [(await loadTabs(b.client, b.key)).view, await reader.tabs(b.client, b.key)]) {
          expect(view.devices[0]!.windows).toEqual(snapshotWindows(state.tabs));
        }
      }
    }
    expect(sent.filter(({ id }) => id === a.deviceId)).toHaveLength(1);
    expect(sent.filter(({ id }) => id === `${a.deviceId}.1`).length).toBeGreaterThan(2);
    expect(Math.max(...sent.slice(1).map(({ size }) => size))).toBeLessThan(600);
  });

  it('builds no change on the ones that a merge with a lost answer replaced', async () => {
    const { c, state } = collection(
      Array.from({ length: 100 }, (_, i) => tab({ index: i, url: `https://site-${i}.example/${'a'.repeat(200)}` })),
    );
    await c.collectOutgoing();
    await c.onUploaded();
    // Long addresses add up well before 64 changes, and the last of them brings the merge forward.
    let id = '';
    for (let n = 1; id !== 'me.1' || n === 2; n++) {
      if (n > 1) await c.onUploaded();
      state.tabs = state.tabs.with(5, tab({ index: 5, url: `https://site-5.example/${n}/${'b'.repeat(3900)}` }));
      id = (await c.collectOutgoing())[0]!.id;
      expect(n).toBeLessThan(40);
    }
    // It reached the server; onUploaded never ran. A short change would fit beside the others.
    state.tabs = state.tabs.with(5, tab({ index: 5, url: 'https://site-5.example/' }));
    expect((await c.collectOutgoing())[0]!.id).toBe('me.1');
  });

  it('sends every tab again once many have changed', async () => {
    const page = (i: number, n: number) => tab({ index: i, url: `https://site-${i}.example/${n}` });
    const { c, state } = collection(Array.from({ length: 80 }, (_, i) => page(i, 0)));
    const ids: string[] = [];
    const sync = async () => {
      ids.push(...(await c.collectOutgoing()).map((r) => r.id));
      await c.onUploaded();
    };
    await sync();
    for (let i = 0; i < 80; i++) {
      state.tabs = state.tabs.with(i, page(i, 1));
      await sync();
    }
    expect(ids.lastIndexOf('me')).toBe(65);
  });

  // Bytes a change may take, with its share of the snapshots. The smallest record takes 335, with its ID.
  it.each([
    [100, 550],
    [5, 350],
    [1, 345],
  ])(
    'sends a changed tab, not all: with %i open, a change takes less than %i bytes',
    async (open, most) => {
      const a = await signupDevice();
      const b = await addDevice(a);
      const page = (i: number, visit = 0) =>
        tab({
          index: i,
          url: `https://www.site-${i}.example/articles/2026/12/a-page-with-a-long-name-${i}-${visit}?ref=home`,
          title: `Article number ${i}.${visit} with a title of the usual length | Site ${i}`,
          favIconUrl: `https://www.site-${i}.example/favicon.ico`,
        });
      const { c, state } = collection(
        Array.from({ length: open }, (_, i) => page(i)),
        a.deviceId,
      );
      let bytes = 0;
      const api = {
        getRecords: a.client.getRecords.bind(a.client),
        uploadRecords: (...args: Parameters<typeof a.client.uploadRecords>) => {
          bytes += args[1].reduce((sum, r) => sum + r.payload.length + r.id.length, 0);
          return a.client.uploadRecords(...args);
        },
      };
      const engine = new SyncEngine(api, a.key, memoryCursors(), {}, 'a');
      await engine.sync(c);
      // 23.6 KB for 100 tabs before snapshots were compressed.
      expect(bytes).toBeLessThan(600 + 140 * open);
      bytes = 0;
      const CHANGES = 200;
      for (let n = 1; n <= CHANGES; n++) {
        const at = (n * 37) % state.tabs.length;
        if (n % 10 === 0 && open > 1) state.tabs = state.tabs.filter((_, i) => i !== at);
        else if (n % 10 === 5 && open > 1) state.tabs = [...state.tabs, { ...page(200 + n), index: 1000 + n }];
        else state.tabs = state.tabs.map((t, i) => (i === at ? { ...page(i, n), index: t.index } : t));
        expect((await engine.sync(c)).uploaded).toBe(1);
        if (n % 20 === 0 || n < 5) {
          const [seen] = (await loadTabs(b.client, b.key)).view.devices;
          expect(seen!.windows).toEqual(snapshotWindows(state.tabs));
        }
      }
      expect(bytes / CHANGES).toBeLessThan(most);
    },
    60_000,
  );
});
