import { describe, expect, it } from 'vitest';

import { BookmarksCollection } from '@/collections/bookmarks';
import { LOCAL_BOOKMARKS, createBookmarkStore } from '@/lib/bookmark-store';
import { type RecordApi, SyncEngine } from '@/sync/engine';

import { FakeBookmarks } from './fake-bookmarks';
import { type TestDevice, addDevice, memoryCursors, serverUrl, signupDevice } from './helpers';

function profile(device: TestDevice, name: string, api: RecordApi = device.client) {
  const bookmarks = new FakeBookmarks('chrome');
  let cursors = memoryCursors();
  const engine = new SyncEngine(
    api,
    device.key,
    { get: (n) => cursors.get(n), set: (n, c) => cursors.set(n, c) },
    {},
    name,
  );
  const collection = new BookmarksCollection({
    api: bookmarks,
    store: createBookmarkStore(device.key.collection(LOCAL_BOOKMARKS), `safety-${name}-${crypto.randomUUID()}`),
    flavor: 'chrome',
  });
  return {
    bookmarks,
    sync: () => engine.sync(collection),
    forgetCursor: () => {
      cursors = memoryCursors();
    },
  };
}

const toolbar = (p: ReturnType<typeof profile>) => p.bookmarks.shape(p.bookmarks.root('toolbar'));

describe('what the server can do to local bookmarks', () => {
  it('claiming purged tombstones and listing nothing does not delete them', async () => {
    const a = await signupDevice();
    let lie = false;
    const api: RecordApi = {
      getRecords: async (c, q) => {
        const page = await a.client.getRecords(c, q);
        return lie ? { ...page, records: [], next: null, tombstones_purged_until: Number.MAX_SAFE_INTEGER } : page;
      },
      uploadRecords: (c, r, s) => a.client.uploadRecords(c, r, s),
    };
    const A = profile(a, 'a', api);
    for (const t of ['one', 'two']) {
      await A.bookmarks.create({ parentId: A.bookmarks.root('toolbar'), title: t, url: `https://${t}.example/` });
    }
    await A.sync();
    lie = true;
    await A.sync();
    expect(toolbar(A)).toHaveLength(2);
  });

  it('applies many genuine deletions when a device reads everything again', async () => {
    const a = await signupDevice();
    const A = profile(a, 'a');
    const B = profile(await addDevice(a), 'b');
    for (let i = 0; i < 20; i++) {
      await A.bookmarks.create({ parentId: A.bookmarks.root('toolbar'), title: `b${i}`, url: `https://${i}.example/` });
    }
    for (const p of [A, B]) await p.sync();
    for (const n of B.bookmarks.shape(B.bookmarks.root('toolbar')).slice(0, 15)) {
      await B.bookmarks.remove(B.bookmarks.find((x) => n === `${x.title} <${x.url}>`)!.id);
    }
    await B.sync();
    // A's cursor is lost, so it lists the whole collection, tombstones included.
    A.forgetCursor();
    await A.sync();
    for (const p of [B, A, B]) await p.sync();
    expect(toolbar(A)).toHaveLength(5);
    expect(toolbar(B)).toHaveLength(5);
  });

  it('a collection emptied without a new epoch is uploaded again', async () => {
    const a = await signupDevice();
    const A = profile(a, 'a');
    for (const t of ['one', 'two', 'three']) {
      await A.bookmarks.create({ parentId: A.bookmarks.root('toolbar'), title: t, url: `https://${t}.example/` });
    }
    await A.sync();
    const deleted = await fetch(`${serverUrl()}/v1/collections/bookmarks`, {
      method: 'DELETE',
      headers: { authorization: `Bearer ${a.client.token}` },
    });
    expect(deleted.status).toBe(204);
    await A.bookmarks.create({ parentId: A.bookmarks.root('toolbar'), title: 'four', url: 'https://four.example/' });
    await A.sync();
    const C = profile(await addDevice(a), 'c');
    await C.sync();
    expect(toolbar(C)).toHaveLength(4);
  });
});

describe('a collection wiped on the server', () => {
  it('is filled again by a device that held records of it, even after a new device wrote to it', async () => {
    const a = await signupDevice();
    const A = profile(a, 'a');
    for (const t of ['one', 'two', 'three']) {
      await A.bookmarks.create({ parentId: A.bookmarks.root('toolbar'), title: t, url: `https://${t}.example/` });
    }
    await A.sync();
    const deleted = await fetch(`${serverUrl()}/v1/collections/bookmarks`, {
      method: 'DELETE',
      headers: { authorization: `Bearer ${a.client.token}` },
    });
    expect(deleted.status).toBe(204);
    // A new device writes first, so the collection's timestamp is already past A's cursor.
    const N = profile(await addDevice(a), 'n');
    await N.bookmarks.create({ parentId: N.bookmarks.root('toolbar'), title: 'new', url: 'https://new.example/' });
    await N.sync();
    await A.sync();
    const C = profile(await addDevice(a), 'c');
    await C.sync();
    expect(toolbar(C)).toHaveLength(4);
  });
});

describe('merging bookmarks', () => {
  it('first syncs that race do not duplicate what both browsers had', async () => {
    const a = await signupDevice();
    const bDevice = await addDevice(a);
    const A = profile(a, 'a');
    let raced = false;
    // B's first upload is preceded by A's first sync, as when both are switched on at once.
    const api: RecordApi = {
      getRecords: (c, q) => bDevice.client.getRecords(c, q),
      uploadRecords: async (c, r, s) => {
        if (!raced) {
          raced = true;
          await A.sync();
        }
        return bDevice.client.uploadRecords(c, r, s);
      },
    };
    const B = profile(bDevice, 'b', api);
    for (const p of [A, B]) {
      await p.bookmarks.create({ parentId: p.bookmarks.root('toolbar'), title: 'Same', url: 'https://same.example/' });
    }
    for (const p of [B, A, B, A, B]) await p.sync();
    expect(toolbar(B)).toEqual(['Same <https://same.example/>']);
    expect(toolbar(A)).toEqual(['Same <https://same.example/>']);
  });

  it('a bookmark moved into a new folder stays there when another device renames it', async () => {
    const a = await signupDevice();
    const A = profile(a, 'a');
    const B = profile(await addDevice(a), 'b');
    const x = await A.bookmarks.create({
      parentId: A.bookmarks.root('other'),
      title: 'Old',
      url: 'https://x.example/',
    });
    for (const p of [A, B, A, B]) await p.sync();
    const bx = B.bookmarks.find((n) => n.url === 'https://x.example/')!;
    const folder = await B.bookmarks.create({ parentId: B.bookmarks.root('other'), title: 'New folder' });
    await B.bookmarks.move(bx.id, { parentId: folder.id });
    await A.bookmarks.update(x.id, { title: 'Renamed' });
    await A.sync();
    for (const p of [B, A, B, A]) await p.sync();
    expect(B.bookmarks.shape(B.bookmarks.root('other'))).toEqual([
      { 'New folder': [expect.stringContaining('x.example')] },
    ]);
  });
});
