import { describe, expect, it } from 'vitest';

import {
  BookmarksCollection,
  CHROME_MENU_FOLDER_TITLE,
  type Flavor,
  applyOrder,
  parseBookmarkRecord,
} from '@/collections/bookmarks';
import { LOCAL_BOOKMARKS, clearBookmarkState, createBookmarkStore } from '@/lib/bookmark-store';
import { openUbsDb } from '@/lib/db';
import { type RecordApi, SyncEngine } from '@/sync/engine';

import { FakeBookmarks } from './fake-bookmarks';
import {
  type TestDevice,
  addDevice,
  forgettingTombstones,
  memoryCursors,
  restorableServer,
  signupDevice,
} from './helpers';

function browserProfile(device: TestDevice, flavor: Flavor, name: string, api: RecordApi = device.client) {
  const bookmarks = new FakeBookmarks(flavor);
  const fresh = () => {
    const dbName = `test-${name}-${crypto.randomUUID()}`;
    const cursors = memoryCursors();
    const engine = new SyncEngine(api, device.key, cursors, {}, name);
    const collection = new BookmarksCollection({
      api: bookmarks,
      store: createBookmarkStore(device.key.collection(LOCAL_BOOKMARKS), dbName),
      flavor,
    });
    return { dbName, cursors, sync: () => engine.sync(collection) };
  };
  let state = fresh();
  return {
    bookmarks,
    get dbName() {
      return state.dbName;
    },
    sync: () => state.sync(),
    readUpTo: () => state.cursors.all.get('bookmarks')?.lastModified ?? 0,
    /** Drops all sync state but keeps the browser's bookmarks, as switching bookmark sync off does. */
    forget: () => {
      state = fresh();
    },
  };
}

async function twoProfiles(fa: Flavor, fb: Flavor) {
  const a = await signupDevice();
  const b = await addDevice(a);
  return { a: browserProfile(a, fa, 'a'), b: browserProfile(b, fb, 'b') };
}

type Profile = ReturnType<typeof browserProfile>;

/** Syncs A, B, A, B: enough for both sides to see each other's changes and settle. */
async function settle(a: Profile, b: Profile) {
  for (const p of [a, b, a, b]) await p.sync();
}

/** After settling, another round must change nothing anywhere. */
async function expectStable(a: Profile, b: Profile) {
  for (const p of [a, b]) expect(await p.sync()).toMatchObject({ uploaded: 0, downloaded: 0 });
}

describe('bookmark sync through the real server', () => {
  it('copies a nested toolbar from Chrome to Firefox, in order', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    const bar = a.bookmarks.root('toolbar');
    await a.bookmarks.create({ parentId: bar, title: 'News', url: 'https://news.example/' });
    const folder = await a.bookmarks.create({ parentId: bar, title: 'Work' });
    await a.bookmarks.create({ parentId: folder.id, title: 'Docs', url: 'https://docs.example/' });
    await a.bookmarks.create({ parentId: folder.id, title: 'Mail', url: 'https://mail.example/' });
    await a.bookmarks.create({ parentId: a.bookmarks.root('other'), title: 'Later', url: 'https://later.example/' });

    await settle(a, b);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual([
      'News <https://news.example/>',
      { Work: ['Docs <https://docs.example/>', 'Mail <https://mail.example/>'] },
    ]);
    expect(b.bookmarks.shape(b.bookmarks.root('other'))).toEqual(['Later <https://later.example/>']);
    await expectStable(a, b);
  });

  it("maps Firefox's Bookmarks Menu to a folder in Chrome's Other bookmarks and back", async () => {
    const { a, b } = await twoProfiles('firefox', 'chrome');
    await a.bookmarks.create({ parentId: a.bookmarks.root('menu'), title: 'Menu item', url: 'https://menu.example/' });
    await settle(a, b);

    expect(b.bookmarks.shape(b.bookmarks.root('other'))).toEqual([
      { [CHROME_MENU_FOLDER_TITLE]: ['Menu item <https://menu.example/>'] },
    ]);
    // Adding to that folder in Chrome lands in Firefox's real menu, which stays a root.
    const menuFolder = b.bookmarks.find((n) => n.title === CHROME_MENU_FOLDER_TITLE)!;
    await b.bookmarks.create({ parentId: menuFolder.id, title: 'From Chrome', url: 'https://chrome.example/' });
    await settle(a, b);
    expect(a.bookmarks.shape(a.bookmarks.root('menu'))).toEqual([
      'Menu item <https://menu.example/>',
      'From Chrome <https://chrome.example/>',
    ]);
    expect(a.bookmarks.shape(a.bookmarks.root('other'))).toEqual([]);
    await expectStable(a, b);
  });

  it('keeps Firefox separators in place when Chrome (which has none) edits the folder', async () => {
    const { a, b } = await twoProfiles('firefox', 'chrome');
    const bar = a.bookmarks.root('toolbar');
    await a.bookmarks.create({ parentId: bar, title: 'One', url: 'https://one.example/' });
    await a.bookmarks.create({ parentId: bar, type: 'separator' });
    await a.bookmarks.create({ parentId: bar, title: 'Two', url: 'https://two.example/' });
    await settle(a, b);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual([
      'One <https://one.example/>',
      'Two <https://two.example/>',
    ]);

    await b.bookmarks.create({ parentId: b.bookmarks.root('toolbar'), title: 'Three', url: 'https://three.example/' });
    await settle(a, b);
    expect(a.bookmarks.shape(bar)).toEqual([
      'One <https://one.example/>',
      '---',
      'Two <https://two.example/>',
      'Three <https://three.example/>',
    ]);
    await expectStable(a, b);
  });

  it('does not duplicate bookmarks both browsers already had before the first sync', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    for (const p of [a, b]) {
      const folder = await p.bookmarks.create({ parentId: p.bookmarks.root('toolbar'), title: 'Shared' });
      await p.bookmarks.create({ parentId: folder.id, title: 'Same', url: 'https://same.example/' });
    }
    await b.bookmarks.create({ parentId: b.bookmarks.root('toolbar'), title: 'Only B', url: 'https://b.example/' });
    await settle(a, b);
    const expected = [{ Shared: ['Same <https://same.example/>'] }, 'Only B <https://b.example/>'];
    expect(a.bookmarks.shape(a.bookmarks.root('toolbar'))).toEqual(expected);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual(expected);
    await expectStable(a, b);
  });

  it('switched off and on again, matches what changed elsewhere meanwhile instead of copying it', async () => {
    const { a, b } = await twoProfiles('firefox', 'chrome');
    const bar = a.bookmarks.root('toolbar');
    const folder = await a.bookmarks.create({ parentId: bar, title: 'Reading' });
    const renamed = await a.bookmarks.create({
      parentId: folder.id,
      title: 'Old name',
      url: 'https://renamed.example/',
    });
    const moved = await a.bookmarks.create({ parentId: folder.id, title: 'Moved', url: 'https://moved.example/' });
    await a.bookmarks.create({ parentId: folder.id, title: 'Same', url: 'https://same.example/' });
    await a.bookmarks.create({ parentId: a.bookmarks.root('menu'), title: 'Menu item', url: 'https://menu.example/' });
    await settle(a, b);

    // Chrome switches bookmark sync off; meanwhile Firefox renames one and moves another.
    b.forget();
    await a.bookmarks.update(renamed.id, { title: 'New name' });
    await a.bookmarks.move(moved.id, { parentId: bar });
    await a.sync();
    await b.bookmarks.create({
      parentId: b.bookmarks.root('toolbar'),
      title: 'While off',
      url: 'https://off.example/',
    });

    await settle(a, b);
    const expected = [
      { Reading: ['New name <https://renamed.example/>', 'Same <https://same.example/>'] },
      // The device switched back on keeps its own order of a folder both changed.
      'While off <https://off.example/>',
      'Moved <https://moved.example/>',
    ];
    expect(a.bookmarks.shape(bar)).toEqual(expected);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual(expected);
    expect(b.bookmarks.shape(b.bookmarks.root('other'))).toEqual([
      { [CHROME_MENU_FOLDER_TITLE]: ['Menu item <https://menu.example/>'] },
    ]);
    await expectStable(a, b);
  });

  it('matches identical bookmarks in place before matching others by URL', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    for (const p of [a, b]) {
      for (const title of ['Work', 'Home']) {
        const folder = await p.bookmarks.create({ parentId: p.bookmarks.root('toolbar'), title });
        await p.bookmarks.create({ parentId: folder.id, title: 'Mail', url: 'https://mail.example/' });
      }
    }
    await settle(a, b);
    const expected = [{ Work: ['Mail <https://mail.example/>'] }, { Home: ['Mail <https://mail.example/>'] }];
    expect(a.bookmarks.shape(a.bookmarks.root('toolbar'))).toEqual(expected);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual(expected);
    await expectStable(a, b);
  });

  it('keeps bookmarks added to the same folder on both devices at once', async () => {
    const { a, b } = await twoProfiles('firefox', 'chrome');
    const folder = await a.bookmarks.create({ parentId: a.bookmarks.root('other'), title: 'Reading' });
    await settle(a, b);
    const bFolder = b.bookmarks.find((n) => n.title === 'Reading')!;
    await a.bookmarks.create({ parentId: folder.id, title: 'From A', url: 'https://a.example/' });
    await b.bookmarks.create({ parentId: bFolder.id, title: 'From B', url: 'https://b.example/' });
    await settle(a, b);
    for (const p of [a, b]) {
      const f = p.bookmarks.find((n) => n.title === 'Reading')!;
      expect(p.bookmarks.shape(f.id)).toEqual(
        expect.arrayContaining(['From A <https://a.example/>', 'From B <https://b.example/>']),
      );
    }
    expect(a.bookmarks.shape(folder.id)).toEqual(b.bookmarks.shape(bFolder.id));
    await expectStable(a, b);
  });

  it('matches a folder renamed on the account by its bookmarks when a device lost its sync state', async () => {
    for (const [fa, fb] of [
      ['chrome', 'firefox'],
      ['chrome', 'chrome'],
    ] as const) {
      const { a, b } = await twoProfiles(fa, fb);
      const f = await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'Old' });
      await a.bookmarks.create({ parentId: f.id, title: 'In', url: 'https://in.example/' });
      await settle(a, b);
      b.forget();
      await a.bookmarks.update(f.id, { title: 'New' });
      await settle(a, b);
      for (const p of [a, b]) {
        expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual([{ New: ['In <https://in.example/>'] }]);
      }
      await expectStable(a, b);
    }
  });

  it('does not adopt a local folder that shares only one URL with a renamed account folder', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const reading = await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'Reading' });
    await a.bookmarks.create({ parentId: reading.id, title: 'HN', url: 'https://hn.example/' });
    await a.bookmarks.create({ parentId: reading.id, title: 'Lobsters', url: 'https://lobsters.example/' });
    await a.sync();
    const work = await b.bookmarks.create({ parentId: b.bookmarks.root('toolbar'), title: 'Work Projects' });
    await b.bookmarks.create({ parentId: work.id, title: 'HN', url: 'https://hn.example/' });
    for (let i = 0; i < 8; i++) {
      await b.bookmarks.create({ parentId: work.id, title: `w${i}`, url: `https://w${i}.example/` });
    }
    await settle(a, b);
    for (const p of [a, b]) {
      const names = p.bookmarks.shape(p.bookmarks.root('toolbar')).map((n) => Object.keys(n as object)[0]);
      expect(names.sort()).toEqual(['Reading', 'Work Projects']);
    }
    await expectStable(a, b);
  });

  it('propagates renames, URL edits, moves and reorders', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    const bar = a.bookmarks.root('toolbar');
    const x = await a.bookmarks.create({ parentId: bar, title: 'X', url: 'https://x.example/' });
    const y = await a.bookmarks.create({ parentId: bar, title: 'Y', url: 'https://y.example/' });
    const z = await a.bookmarks.create({ parentId: bar, title: 'Z', url: 'https://z.example/' });
    const folder = await a.bookmarks.create({ parentId: a.bookmarks.root('other'), title: 'F' });
    await settle(a, b);

    await a.bookmarks.update(x.id, { title: 'X2', url: 'https://x2.example/' });
    await a.bookmarks.move(z.id, { parentId: bar, index: 0 });
    await a.bookmarks.move(y.id, { parentId: folder.id });
    await settle(a, b);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual([
      'Z <https://z.example/>',
      'X2 <https://x2.example/>',
    ]);
    expect(b.bookmarks.shape(b.bookmarks.root('other'))).toEqual([{ F: ['Y <https://y.example/>'] }]);
    await expectStable(a, b);
  });

  it('propagates deletions, and a remote folder deletion keeps local additions', async () => {
    const { a, b } = await twoProfiles('firefox', 'chrome');
    const folder = await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'Old' });
    const gone = await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'Gone',
      url: 'https://gone.example/',
    });
    await a.bookmarks.create({ parentId: folder.id, title: 'Inside', url: 'https://inside.example/' });
    await settle(a, b);

    // B adds to the folder while A deletes it (and another bookmark).
    const bFolder = b.bookmarks.find((n) => n.title === 'Old')!;
    await b.bookmarks.create({ parentId: bFolder.id, title: 'Rescued', url: 'https://rescued.example/' });
    await a.bookmarks.removeTree(folder.id);
    await a.bookmarks.remove(gone.id);
    await a.sync();
    await settle(b, a);

    const expected = ['Rescued <https://rescued.example/>'];
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual(expected);
    expect(a.bookmarks.shape(a.bookmarks.root('toolbar'))).toEqual(expected);
    await expectStable(a, b);
  });

  it('keeps an edit made on one device while another deleted the bookmark', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    const x = await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'X',
      url: 'https://x.example/',
    });
    await settle(a, b);
    await a.bookmarks.remove(x.id);
    const bx = b.bookmarks.find((n) => n.title === 'X')!;
    await b.bookmarks.update(bx.id, { title: 'X edited' });
    await a.sync();
    await settle(b, a);
    for (const p of [a, b])
      expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual(['X edited <https://x.example/>']);
    await expectStable(a, b);
  });

  it('drops bookmarks deleted while it was away longer than the server keeps tombstones', async () => {
    const da = await signupDevice();
    const db = await addDevice(da);
    const server = forgettingTombstones(db.client);
    const a = browserProfile(da, 'chrome', 'a');
    const b = browserProfile(db, 'firefox', 'b', server.api);
    const bar = a.bookmarks.root('toolbar');
    await a.bookmarks.create({ parentId: bar, title: 'Keep', url: 'https://keep.example/' });
    const gone = await a.bookmarks.create({ parentId: bar, title: 'Gone', url: 'https://gone.example/' });
    const edited = await a.bookmarks.create({ parentId: bar, title: 'Edited', url: 'https://edited.example/' });
    await settle(a, b);

    // A deletes two bookmarks; B, away, edits one of them; the tombstones are purged.
    await a.bookmarks.remove(gone.id);
    await a.bookmarks.remove(edited.id);
    await a.sync();
    const be = b.bookmarks.find((n) => n.title === 'Edited')!;
    await b.bookmarks.update(be.id, { title: 'Edited on B' });
    server.forget();
    await settle(b, a);

    // The untouched deletion lands; the edit still wins over its deletion.
    const expected = ['Keep <https://keep.example/>', 'Edited on B <https://edited.example/>'];
    for (const p of [a, b]) expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual(expected);
    await expectStable(a, b);
  });

  it('uploads again what a restore from an older backup lost, deleting nothing', async () => {
    const da = await signupDevice();
    const db = await addDevice(da);
    const serverA = restorableServer(da.client);
    const serverB = restorableServer(db.client);
    const a = browserProfile(da, 'chrome', 'a', serverA.api);
    const b = browserProfile(db, 'firefox', 'b', serverB.api);
    const bar = a.bookmarks.root('toolbar');
    const kept = await a.bookmarks.create({ parentId: bar, title: 'Keep', url: 'https://keep.example/' });
    await a.bookmarks.create({ parentId: bar, title: 'Other', url: 'https://other.example/' });
    await settle(a, b);
    const backup = a.readUpTo();

    // After the backup, A adds a bookmark and renames one; then the server is
    // restored from that backup, losing both.
    await a.bookmarks.create({ parentId: bar, title: 'Late', url: 'https://late.example/' });
    await a.bookmarks.update(kept.id, { title: 'Keep v2' });
    await a.sync();
    serverA.restore(backup, a.readUpTo());
    serverB.restore(backup, a.readUpTo());
    await settle(a, b);

    const expected = [
      'Keep v2 <https://keep.example/>',
      'Other <https://other.example/>',
      'Late <https://late.example/>',
    ];
    for (const p of [a, b]) expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual(expected);
    await expectStable(a, b);
  });

  it('converges when both devices rename the same bookmark', async () => {
    const { a, b } = await twoProfiles('firefox', 'firefox');
    const x = await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'X',
      url: 'https://x.example/',
    });
    await settle(a, b);
    await a.bookmarks.update(x.id, { title: 'From A' });
    await b.bookmarks.update(b.bookmarks.find((n) => n.title === 'X')!.id, { title: 'From B' });
    await settle(a, b);
    expect(a.bookmarks.shape(a.bookmarks.root('toolbar'))).toEqual(b.bookmarks.shape(b.bookmarks.root('toolbar')));
    await expectStable(a, b);
  });

  it('leaves bookmarks it cannot sync alone', async () => {
    const { a, b } = await twoProfiles('firefox', 'chrome');
    await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'Local file',
      url: 'file:///home/me/notes.txt',
    });
    await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'Query', url: 'place:sort=8' });
    await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'Bookmarklet',
      url: 'javascript:alert(1)',
    });
    await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'Web', url: 'https://web.example/' });
    await settle(a, b);
    expect(b.bookmarks.shape(b.bookmarks.root('toolbar'))).toEqual(['Web <https://web.example/>']);
    expect(a.bookmarks.shape(a.bookmarks.root('toolbar'))).toHaveLength(4);
    await expectStable(a, b);
  });
});

describe('bookmark state on disk', () => {
  it('is sealed, so no title or URL is readable', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'Secret',
      url: 'https://secret.example/',
    });
    await settle(a, b);
    for (const p of [a, b]) {
      const db = await openUbsDb(p.dbName);
      const stored = [...(await db.getAll('bookmarkMirror')), ...(await db.getAll('bookmarkStaged'))];
      expect(stored.length).toBeGreaterThan(0);
      for (const value of stored) expect(new TextDecoder().decode(value)).not.toMatch(/secret/i);
    }
  });
  it('is all gone once bookmark sync is switched off', async () => {
    const a = browserProfile(await signupDevice(), 'chrome', 'a');
    await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'X', url: 'https://x.example/' });
    await a.sync();
    await clearBookmarkState(a.dbName);
    const db = await openUbsDb(a.dbName);
    for (const store of ['bookmarkMap', 'bookmarkMirror', 'bookmarkStaged'] as const) {
      expect(await db.count(store), store).toBe(0);
    }
  });
});

describe('applyOrder', () => {
  it('puts parents before children even when the feed order is reversed', () => {
    const remote = new Map([
      ['child', { type: 'bookmark' as const, parentId: 'folder', title: 'c', url: 'https://c.example/' }],
      ['folder', { type: 'folder' as const, parentId: 'toolbar', title: 'f', children: ['child'] }],
      ['toolbar', { type: 'folder' as const, parentId: 'places', title: '', children: ['folder'] }],
    ]);
    const staged = new Map([
      ['child', null],
      ['folder', null],
      ['orphan', null],
    ]);
    expect(applyOrder(remote, staged)).toEqual(['folder', 'child', 'orphan']);
  });
});

describe('parseBookmarkRecord', () => {
  it.each([
    ['unknown type', { type: 'query', parentId: 'toolbar' }],
    ['file URL', { type: 'bookmark', parentId: 'toolbar', title: 'x', url: 'file:///etc/passwd' }],
    ['bookmarklet', { type: 'bookmark', parentId: 'toolbar', title: 'x', url: 'javascript:alert(1)' }],
    ['folder without children', { type: 'folder', parentId: 'toolbar', title: 'x' }],
    ['missing parent', { type: 'separator' }],
  ])('rejects %s', (_, data) => {
    expect(parseBookmarkRecord(data)).toBeNull();
  });

  it('dedupes child lists', () => {
    expect(parseBookmarkRecord({ type: 'folder', parentId: 'toolbar', title: 'f', children: ['a', 'a', 'b'] })).toEqual(
      {
        type: 'folder',
        parentId: 'toolbar',
        title: 'f',
        children: ['a', 'b'],
      },
    );
  });
});
