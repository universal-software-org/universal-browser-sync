import { describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { BrowseCache, HISTORY_PAGE, UNSORTED_LABEL, bookmarkTree } from '@/background/browse';
import { Controller } from '@/background/controller';
import type { BookmarkRecord } from '@/collections/bookmarks';
import { accountItem } from '@/lib/page-state';
import { type Outgoing, SyncEngine } from '@/sync/engine';

import {
  MemoryCollection,
  PASSPHRASE,
  type TestDevice,
  memoryCursors,
  serverUrl,
  signupDevice,
  uniqueLogin,
} from './helpers';

async function upload(device: TestDevice, name: string, records: Outgoing[]): Promise<void> {
  const collection = new MemoryCollection(name);
  collection.pending = records;
  await new SyncEngine(device.client, device.key, memoryCursors(), {}, device.deviceId).sync(collection);
}

const visit = (url: string, title: string, at: number) => ({ url, title, visits: [at, at - 1000] });

describe('bookmarkTree', () => {
  it('shows an item under its own folder, though an out-of-date list elsewhere still names it', () => {
    const records = new Map<string, BookmarkRecord>([
      ['toolbar', { type: 'folder', parentId: 'places', title: '', children: ['moved'] }],
      ['other', { type: 'folder', parentId: 'places', title: '', children: [] }],
      ['moved', { type: 'bookmark', parentId: 'other', title: 'Moved', url: 'https://moved.example/' }],
    ]);
    expect(bookmarkTree(records)).toEqual([
      expect.objectContaining({ children: [expect.objectContaining({ title: 'Moved' })], title: 'Other bookmarks' }),
    ]);
  });

  it('orders children, labels roots, keeps separators and collects orphans', () => {
    const records = new Map<string, BookmarkRecord>([
      ['toolbar', { type: 'folder', parentId: 'places', title: '', children: ['b', 'sep', 'a'] }],
      ['a', { type: 'bookmark', parentId: 'toolbar', title: 'A', url: 'https://a.example/' }],
      ['b', { type: 'folder', parentId: 'toolbar', title: 'Folder B', children: ['b1'] }],
      ['b1', { type: 'bookmark', parentId: 'b', title: '', url: 'https://b1.example/' }],
      ['sep', { type: 'separator', parentId: 'toolbar' }],
      // Names the toolbar as parent without being listed: follows the listed ones.
      ['late', { type: 'bookmark', parentId: 'toolbar', title: 'Late', url: 'https://late.example/' }],
      ['orphan', { type: 'bookmark', parentId: 'gone', title: 'Orphan', url: 'https://orphan.example/' }],
      // A cycle must not loop forever, and each item appears once.
      ['x', { type: 'folder', parentId: 'y', title: 'X', children: ['y'] }],
      ['y', { type: 'folder', parentId: 'x', title: 'Y', children: ['x'] }],
    ]);
    const roots = bookmarkTree(records);
    expect(roots.map((r) => r.kind === 'folder' && r.title)).toEqual(['Bookmarks toolbar', UNSORTED_LABEL]);
    expect(roots[0]).toEqual({
      kind: 'folder',
      title: 'Bookmarks toolbar',
      children: [
        {
          kind: 'folder',
          title: 'Folder B',
          children: [{ kind: 'bookmark', title: 'https://b1.example/', url: 'https://b1.example/' }],
        },
        { kind: 'separator' },
        { kind: 'bookmark', title: 'A', url: 'https://a.example/' },
        { kind: 'bookmark', title: 'Late', url: 'https://late.example/' },
      ],
    });
    const unsorted = roots[1]!.kind === 'folder' ? roots[1]!.children : [];
    expect(unsorted).toEqual([
      { kind: 'bookmark', title: 'Orphan', url: 'https://orphan.example/' },
      { kind: 'folder', title: 'X', children: [{ kind: 'folder', title: 'Y', children: [] }] },
    ]);
  });
});

describe('BrowseCache against the server', () => {
  it('loads every bookmark, leaving out deleted ones', async () => {
    const device = await signupDevice();
    await upload(device, 'bookmarks', [
      { id: 'other', data: { type: 'folder', parentId: 'places', title: '', children: ['kept', 'deleted'] } },
      { id: 'kept', data: { type: 'bookmark', parentId: 'other', title: 'Kept', url: 'https://kept.example/' } },
      { id: 'deleted', data: { type: 'bookmark', parentId: 'other', title: 'Gone', url: 'https://gone.example/' } },
    ]);
    await upload(device, 'bookmarks', [{ id: 'deleted', data: null }]);

    const view = await new BrowseCache().bookmarks(device.client, device.key);
    expect(view.roots).toEqual([
      {
        kind: 'folder',
        title: 'Other bookmarks',
        children: [{ kind: 'bookmark', title: 'Kept', url: 'https://kept.example/' }],
      },
    ]);
  });

  it('pages history newest first, and starts over on refresh', async () => {
    const device = await signupDevice();
    // A batch keeps the order it was sent in: h249, sent last, comes first.
    const older = Array.from({ length: 250 }, (_, i) => {
      const id = `h${String(i).padStart(3, '0')}`;
      return { id, data: visit(`https://example.com/${id}`, id, 1_000_000 + i) };
    });
    await upload(device, 'history', older);
    await upload(device, 'history', [{ id: 'deleted', data: { url: 'https://example.com/x', deleted: true } }]);
    await upload(device, 'history', [{ id: 'newest', data: visit('https://example.com/new', 'New', 2_000_000) }]);

    const cache = new BrowseCache();
    let view = await cache.history(device.client, device.key);
    expect(view.items).toHaveLength(HISTORY_PAGE - 1); // the tombstone took a slot
    expect(view.items.slice(0, 2).map((i) => i.title)).toEqual(['New', 'h249']);
    expect(view.items[0]).toMatchObject({ url: 'https://example.com/new', lastVisit: 2_000_000, visitCount: 2 });
    expect(view.hasMore).toBe(true);

    // Without `more`, the cached pages come back as they are.
    expect((await cache.history(device.client, device.key)).items).toHaveLength(HISTORY_PAGE - 1);

    view = await cache.history(device.client, device.key, { more: true });
    view = await cache.history(device.client, device.key, { more: true });
    expect(view.hasMore).toBe(false);
    expect(view.items).toHaveLength(251);
    expect(view.items.at(-1)!.title).toBe('h000');
    expect(new Set(view.items.map((i) => i.url)).size).toBe(251);

    view = await cache.history(device.client, device.key, { refresh: true });
    expect(view.items).toHaveLength(HISTORY_PAGE - 1);
  });

  it('brings bookmarks up to date, fetching only what changed', async () => {
    const device = await signupDevice();
    await upload(device, 'bookmarks', [
      { id: 'other', data: { type: 'folder', parentId: 'places', title: '', children: ['a', 'b'] } },
      { id: 'a', data: { type: 'bookmark', parentId: 'other', title: 'A', url: 'https://a.example/' } },
      { id: 'b', data: { type: 'bookmark', parentId: 'other', title: 'B', url: 'https://b.example/' } },
    ]);
    const queries: number[] = [];
    const api = {
      getRecords: (name: string, query: { since?: number }) => {
        queries.push(query.since ?? 0);
        return device.client.getRecords(name, query);
      },
    };
    const cache = new BrowseCache();
    await cache.bookmarks(api, device.key);
    await upload(device, 'bookmarks', [
      { id: 'a', data: { type: 'bookmark', parentId: 'other', title: 'A renamed', url: 'https://a.example/' } },
      { id: 'b', data: null },
    ]);

    const view = await cache.bookmarks(api, device.key);
    expect(view.roots[0]).toMatchObject({
      children: [{ kind: 'bookmark', title: 'A renamed', url: 'https://a.example/' }],
    });
    expect(queries).toHaveLength(2);
    expect(queries[1]).toBeGreaterThan(0);
  });

  it('moves changed history to the top and drops deleted pages', async () => {
    const device = await signupDevice();
    await upload(device, 'history', [
      { id: 'a', data: visit('https://example.com/a', 'A', 1_000) },
      { id: 'b', data: visit('https://example.com/b', 'B', 2_000) },
      { id: 'c', data: visit('https://example.com/c', 'C', 3_000) },
    ]);
    const cache = new BrowseCache();
    expect((await cache.history(device.client, device.key)).items.map((i) => i.title)).toEqual(['C', 'B', 'A']);

    await upload(device, 'history', [
      { id: 'a', data: visit('https://example.com/a', 'A again', 4_000) },
      { id: 'b', data: { url: 'https://example.com/b', deleted: true } },
      { id: 'd', data: visit('https://example.com/d', 'D', 5_000) },
    ]);
    const view = await cache.history(device.client, device.key);
    expect(view.items.map((i) => i.title)).toEqual(['D', 'A again', 'C']);
    expect(view.hasMore).toBe(false);
  });

  it('starts history over when more than a page changed', async () => {
    const device = await signupDevice();
    await upload(device, 'history', [{ id: 'old', data: visit('https://example.com/old', 'Old', 1_000) }]);
    const cache = new BrowseCache();
    await cache.history(device.client, device.key);
    await upload(
      device,
      'history',
      Array.from({ length: HISTORY_PAGE + 1 }, (_, i) => ({
        id: `n${i}`,
        data: visit(`https://example.com/n${i}`, `N${i}`, 2_000 + i),
      })),
    );
    const view = await cache.history(device.client, device.key);
    expect(view.items).toHaveLength(HISTORY_PAGE);
    expect(view.items[0]!.title).toBe(`N${HISTORY_PAGE}`);
    expect(view.hasMore).toBe(true);
  });

  it('falls back to the last copy, with the error, when fetching fails', async () => {
    const device = await signupDevice();
    await upload(device, 'history', [{ id: 'a', data: visit('https://example.com/a', 'A', 1_000) }]);
    await upload(device, 'bookmarks', [
      { id: 'other', data: { type: 'folder', parentId: 'places', title: '', children: ['b'] } },
      { id: 'b', data: { type: 'bookmark', parentId: 'other', title: 'B', url: 'https://b.example/' } },
    ]);
    let offline = false;
    const api: Parameters<BrowseCache['history']>[0] = {
      getRecords: (name, query) =>
        offline ? Promise.reject(new Error('Server unreachable')) : device.client.getRecords(name, query),
    };
    const cache = new BrowseCache();
    offline = true;
    // Nothing loaded yet: the error is all there is.
    await expect(cache.history(api, device.key)).rejects.toThrow('Server unreachable');
    offline = false;
    const history = await cache.history(api, device.key);
    const bookmarks = await cache.bookmarks(api, device.key);
    const tabs = await cache.tabs(api, device.key);

    offline = true;
    for (const refresh of [false, true]) {
      expect(await cache.history(api, device.key, { refresh })).toEqual({ ...history, error: 'Server unreachable' });
      expect(await cache.bookmarks(api, device.key, { refresh })).toEqual({
        ...bookmarks,
        error: 'Server unreachable',
      });
    }
    expect(await cache.tabs(api, device.key)).toEqual({ ...tabs, error: 'Server unreachable' });

    // Back online, the copy kept through the failed refresh is brought up to date as usual.
    offline = false;
    await upload(device, 'history', [{ id: 'c', data: visit('https://example.com/c', 'C', 2_000) }]);
    const updated = await cache.history(api, device.key);
    expect(updated.error).toBeUndefined();
    expect(updated.items.map((i) => i.title)).toEqual(['C', 'A']);

    // A lock clears the copy, so there is nothing to fall back to.
    cache.clear();
    offline = true;
    await expect(cache.bookmarks(api, device.key)).rejects.toThrow('Server unreachable');
  });

  it('fetches open tabs in full once, then only what changed, and in full again a day later', async () => {
    const device = await signupDevice();
    const window = (url: string) => [[{ url, title: url, pinned: false }]];
    const snapshot = (id: string, url: string) => ({
      id,
      data: { deviceId: id, deviceName: id, browser: 'firefox', updated: 1, base: 'b', windows: window(url) },
    });
    let fetched = 0;
    const api: Parameters<BrowseCache['tabs']>[0] = {
      getRecords: async (name, query) => {
        const page = await device.client.getRecords(name, query);
        fetched += page.records.length;
        return page;
      },
    };
    const look = async () => {
      fetched = 0;
      const { devices } = await cache.tabs(api, device.key);
      return { fetched, urls: devices.map((d) => d.windows[0]![0]!.url).sort() };
    };
    const cache = new BrowseCache();
    await upload(device, 'tabs', [snapshot('one', 'https://one.example/'), snapshot('two', 'https://two.example/')]);
    expect(await look()).toEqual({ fetched: 2, urls: ['https://one.example/', 'https://two.example/'] });
    expect((await look()).fetched).toBe(0);
    await upload(device, 'tabs', [
      { id: 'one.1', data: { base: 'b', updated: 2, windows: window('https://new.example/') } },
    ]);
    expect(await look()).toEqual({ fetched: 1, urls: ['https://new.example/', 'https://two.example/'] });

    vi.useFakeTimers({ toFake: ['Date'], now: Date.now() + 25 * 3600 * 1000 });
    try {
      expect((await look()).fetched).toBe(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it('forgets everything on clear, including a load that was running', async () => {
    const device = await signupDevice();
    await upload(device, 'history', [{ id: 'a', data: visit('https://example.com/a', 'A', 1_000) }]);
    const cache = new BrowseCache();
    const running = cache.history(device.client, device.key);
    cache.clear();
    await running;
    await upload(device, 'history', [{ id: 'b', data: visit('https://example.com/b', 'B', 2_000) }]);
    // Had the running load been cached, this would return only A.
    expect((await cache.history(device.client, device.key)).items.map((i) => i.title)).toEqual(['B', 'A']);
  });
});

describe('browsing through the controller', () => {
  it('keeps decrypted data out of extension storage and drops it on lock', async () => {
    const login = uniqueLogin();
    const controller = new Controller('chrome');
    await controller.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Desk' });
    const { key, client } = await controller.account.requireUnlocked();
    const device = { key, client, deviceId: (await accountItem.getValue())!.deviceId };
    await upload(device, 'history', [{ id: 'a', data: visit('https://example.com/secret', 'Secret', 1_000) }]);
    const tabs = {
      deviceId: 'laptop',
      deviceName: 'Laptop',
      updated: 1,
      windows: [[{ url: 'https://secret.example/' }]],
    };
    await upload(device, 'tabs', [{ id: 'laptop', data: tabs }]);

    const handlers = controller.handlers();
    // Browsing open tabs also refreshes the device list, which is stored on purpose, with its tag.
    const stored = async () => {
      const { devices: _, identityTag: _tag, ...local } = await fakeBrowser.storage.local.get();
      return JSON.stringify([local, await fakeBrowser.storage.session.get()]);
    };
    const before = await stored();
    expect((await handlers.browseHistory({ type: 'browseHistory' })).items).toHaveLength(1);
    await handlers.browseBookmarks({ type: 'browseBookmarks' });
    await handlers.browseTabs({ type: 'browseTabs' });
    const after = await stored();
    expect(after).toEqual(before);
    expect(after).not.toContain('secret');

    await handlers.lock({ type: 'lock' });
    await expect(handlers.browseHistory({ type: 'browseHistory' })).rejects.toThrow();
    await handlers.unlock({ type: 'unlock', passphrase: PASSPHRASE });
    // Locking freed the old key object.
    device.key = (await controller.account.requireUnlocked()).key;
    await upload(device, 'history', [{ id: 'b', data: visit('https://example.com/b', 'B', 2_000) }]);
    // Fetched again after the lock, so B is there without a refresh.
    expect((await handlers.browseHistory({ type: 'browseHistory' })).items.map((i) => i.title)).toEqual([
      'B',
      'Secret',
    ]);
  });

  it('rejects a non-advancing page cursor instead of looping forever', async () => {
    const device = await signupDevice();
    let calls = 0;
    const hostileApi = {
      getRecords: async () => {
        if (++calls > 5) throw new Error('looped past safety guard');
        return {
          records: [],
          last_modified: 10,
          tombstones_purged_until: 0,
          epoch: 'e1',
          restored_until: 0,
          next: { since: 10, after_id: 'a' },
        };
      },
      devices: async () => [],
    };
    await expect(new BrowseCache().bookmarks(hostileApi, device.key)).rejects.toThrow(/cursor did not advance/i);
    expect(calls).toBe(2);
  });
});
