import { describe, expect, it } from 'vitest';

import { type RawTab, TabsCollection, type TabsRecord, parseTabsRecord, snapshotWindows } from '@/collections/tabs';
import { SyncEngine } from '@/sync/engine';

import { addDevice, memoryCursors, memoryItem, signupDevice } from './helpers';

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
    const state = { tabs };
    const remoteTabs = memoryItem<Record<string, TabsRecord>>({});
    const c = new TabsCollection({
      deviceId,
      deviceName: `${deviceId}'s browser`,
      browser: 'firefox',
      readTabs: async () => state.tabs,
      remoteTabs,
      lastUpload: memoryItem<string | null>(null),
      now: () => 1234,
    });
    return { c, state, remoteTabs };
  }

  it('uploads only when the snapshot changes', async () => {
    const { c, state } = collection([tab({ url: 'https://a.example/' })]);
    const first = await c.collectOutgoing();
    expect(first).toHaveLength(1);
    expect(first[0]).toMatchObject({ id: 'me', ttlSecs: 21 * 24 * 3600 });
    await c.onUploaded(first);
    expect(await c.collectOutgoing()).toEqual([]);

    state.tabs = [...state.tabs, tab({ index: 1, url: 'https://b.example/' })];
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('uploads the unchanged snapshot again after the server lost it', async () => {
    const { c } = collection([tab({ url: 'https://a.example/' })]);
    await c.onUploaded(await c.collectOutgoing());
    expect(await c.collectOutgoing()).toEqual([]);
    await c.forgetRemote();
    expect(await c.collectOutgoing()).toHaveLength(1);
  });

  it('ignores its own record and removes tombstoned devices', async () => {
    const { c, remoteTabs } = collection([]);
    const other: TabsRecord = { deviceId: 'other', deviceName: 'Other', browser: 'chrome', updated: 1, windows: [] };
    await c.applyIncoming([
      { id: 'me', modified: 1, schema: 1, deleted: false, data: { ...other, deviceId: 'me' } },
      { id: 'other', modified: 1, schema: 1, deleted: false, data: other },
    ]);
    expect(Object.keys(await remoteTabs.getValue())).toEqual(['other']);
    await c.applyIncoming([{ id: 'other', modified: 2, schema: 1, deleted: true, data: null }]);
    expect(await remoteTabs.getValue()).toEqual({});
  });

  it('shows one device’s tabs on another through the real server', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const devA = collection([tab({ url: 'https://news.example/', title: 'News' })], a.deviceId);
    const devB = collection([tab({ url: 'https://mail.example/' })], b.deviceId);
    const engineA = new SyncEngine(a.client, a.key, memoryCursors(), {}, 'a');
    const engineB = new SyncEngine(b.client, b.key, memoryCursors(), {}, 'b');

    await engineA.sync(devA.c);
    await engineB.sync(devB.c);
    expect(Object.values(await devB.remoteTabs.getValue())).toEqual([
      expect.objectContaining({ deviceId: a.deviceId, windows: [[expect.objectContaining({ title: 'News' })]] }),
    ]);

    devA.state.tabs = [];
    await engineA.sync(devA.c); // also receives B's tabs
    await engineB.sync(devB.c);
    expect((await devB.remoteTabs.getValue())[a.deviceId]?.windows).toEqual([]);
    expect(Object.keys(await devA.remoteTabs.getValue())).toEqual([b.deviceId]);
  });
});
