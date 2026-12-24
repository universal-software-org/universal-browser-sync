import { describe, expect, it } from 'vitest';

import { CHROME_MENU_FOLDER_TITLE, type Flavor, applyOrder, parseBookmarkRecord } from '@/collections/bookmarks';
import { clearBookmarkState } from '@/lib/bookmark-store';
import { openUbsDb } from '@/lib/db';
import type { RecordApi } from '@/sync/engine';

import { type Profile, browserProfile } from './bookmark-profile';
import { addDevice, forgettingTombstones, restorableServer, signupDevice } from './helpers';

async function twoProfiles(fa: Flavor, fb: Flavor) {
  const a = await signupDevice();
  const b = await addDevice(a);
  return { a: browserProfile(a, fa, 'a'), b: browserProfile(b, fb, 'b') };
}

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

  it.each(['toolbar', 'mobile', 'other'] as const)(
    'does not move the account %s bookmarks when a new browser leaves that empty folder out',
    async (root) => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      const folder = await a.bookmarks.create({ parentId: a.bookmarks.root(root), title: 'Work' });
      await a.bookmarks.create({ parentId: folder.id, title: 'Docs', url: 'https://docs.example/' });
      b.bookmarks.hiddenWhenEmpty.add(b.bookmarks.root(root));

      await settle(a, b);
      expect(a.bookmarks.shape(a.bookmarks.root(root))).toEqual([{ Work: ['Docs <https://docs.example/>'] }]);
      expect(b.bookmarks.find((n) => n.title === 'Docs')).toBeDefined();
      await expectStable(a, b);
    },
  );

  it('moves a stand-in folder into the real one once the browser lists it', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const bar = a.bookmarks.root('toolbar');
    await a.bookmarks.create({ parentId: bar, title: 'Docs', url: 'https://docs.example/' });
    b.bookmarks.hiddenWhenEmpty.add(b.bookmarks.root('toolbar'));
    await settle(a, b);

    await b.bookmarks.addByHand(b.bookmarks.root('toolbar'), 'New', 'https://new.example/');
    await b.sync();
    await a.sync();
    const both = ['New <https://new.example/>', 'Docs <https://docs.example/>'];
    for (const p of [a, b]) {
      expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual(expect.arrayContaining(both));
      expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toHaveLength(2);
      expect(p.bookmarks.shape(p.bookmarks.root('other'))).toEqual([]);
    }
    await expectStable(a, b);
  });

  it('switched off and on again, reuses the stand-in folder', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const bar = a.bookmarks.root('toolbar');
    await a.bookmarks.create({ parentId: bar, title: 'Docs', url: 'https://docs.example/' });
    b.bookmarks.hiddenWhenEmpty.add(b.bookmarks.root('toolbar'));
    await settle(a, b);

    b.forget();
    await settle(a, b);
    expect(b.bookmarks.shape(b.bookmarks.root('other'))).toEqual([
      { 'Bookmarks Bar': ['Docs <https://docs.example/>'] },
    ]);
    expect(a.bookmarks.shape(bar)).toEqual(['Docs <https://docs.example/>']);
    await expectStable(a, b);
  });

  it('keeps what only this browser holds when a folder is deleted elsewhere', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const tools = await a.bookmarks.create({ parentId: a.bookmarks.root('toolbar'), title: 'Tools' });
    await a.bookmarks.create({ parentId: tools.id, title: 'Docs', url: 'https://docs.example/' });
    await settle(a, b);
    const theirs = b.bookmarks.find((n) => n.title === 'Tools')!;
    const sub = await b.bookmarks.create({ parentId: theirs.id, title: 'Sub' });
    await b.bookmarks.create({ parentId: sub.id, title: 'Run', url: 'javascript:void(0)' });
    await settle(a, b);

    await a.bookmarks.removeTree(tools.id);
    await settle(a, b);
    expect(b.bookmarks.find((n) => n.title === 'Run')).toBeDefined();
    expect(b.bookmarks.find((n) => n.title === 'Docs')).toBeUndefined();
    await expectStable(a, b);
  });

  it.each(['mover syncs last', 'mover syncs first'])(
    'keeps the contents of a folder moved on one device and deleted on the other (%s)',
    async (order) => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      const bar = a.bookmarks.root('toolbar');
      const project = await a.bookmarks.create({ parentId: bar, title: 'Project' });
      const inner = await a.bookmarks.create({ parentId: project.id, title: 'Inner' });
      await a.bookmarks.create({ parentId: inner.id, title: 'Doc', url: 'https://doc.example/' });
      await a.bookmarks.create({ parentId: bar, title: 'Archive' });
      await settle(a, b);

      await a.bookmarks.removeTree(project.id);
      const id = (title: string) => b.bookmarks.find((n) => n.title === title)!.id;
      await b.bookmarks.move(id('Project'), { parentId: id('Archive') });
      const [first, second] = order === 'mover syncs first' ? [b, a] : [a, b];
      await settle(first, second);
      for (const p of [a, b]) {
        expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual([
          { Archive: [{ Project: [{ Inner: ['Doc <https://doc.example/>'] }] }] },
        ]);
      }
      await expectStable(a, b);
    },
  );

  it('moving everything out of a folder that then gets hidden moves it nowhere else', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const doc = await a.bookmarks.create({ parentId: '1', title: 'Doc', url: 'https://doc.example/' });
    await settle(a, b);

    a.bookmarks.hiddenWhenEmpty.add('1');
    const sub = await a.bookmarks.create({ parentId: '3', title: 'Sub' });
    await a.bookmarks.move(doc.id, { parentId: sub.id });
    await settle(a, b);
    for (const p of [a, b]) {
      expect(p.bookmarks.shape('3')).toEqual([{ Sub: ['Doc <https://doc.example/>'] }]);
      expect(p.bookmarks.shape('2')).toEqual([]);
    }
    await expectStable(a, b);
  });

  it('copes with a folder that becomes hidden partway through applying changes', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const old = await a.bookmarks.create({ parentId: '3', title: 'Old', url: 'https://old.example/' });
    await settle(a, b);

    b.bookmarks.hiddenWhenEmpty.add('3');
    await a.bookmarks.move(old.id, { parentId: '1' });
    await a.bookmarks.create({ parentId: '3', title: 'New', url: 'https://new.example/' });
    await settle(a, b);
    expect(b.bookmarks.find((n) => n.title === 'New')).toBeDefined();
    expect(a.bookmarks.shape('3')).toEqual(['New <https://new.example/>']);
    await expectStable(a, b);
  });

  it('does not take a folder of yours for a stand-in because it has the same name', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    b.bookmarks.hiddenWhenEmpty.add('1');
    const real = await a.bookmarks.create({ parentId: '1', title: 'RealBar' });
    await a.bookmarks.create({ parentId: real.id, title: 'r', url: 'https://r.example/' });
    const mine = await a.bookmarks.create({ parentId: '2', title: 'Bookmarks Bar' });
    const sub = await a.bookmarks.create({ parentId: mine.id, title: 'Imported' });
    await a.bookmarks.create({ parentId: sub.id, title: 'i', url: 'https://i.example/' });
    await settle(a, b);
    await a.bookmarks.create({ parentId: '2', title: 'z', url: 'https://z.example/' });
    await settle(a, b);
    const shapes = [a.bookmarks.shape('1'), a.bookmarks.shape('2')];

    b.forget();
    await settle(a, b);
    expect([a.bookmarks.shape('1'), a.bookmarks.shape('2')]).toEqual(shapes);
    await expectStable(a, b);
  });

  it('a first sync keeps the account order, with what only the new browser had after it', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const add = (p: Profile, n: string) =>
      p.bookmarks.create({ parentId: '1', title: n, url: `https://${n}.example/` });
    for (const n of ['one', 'two', 'three']) await add(a, n);
    await a.sync();
    await add(b, 'mine');
    await add(b, 'three');
    await settle(b, a);
    const expected = ['one', 'two', 'three', 'mine'].map((n) => `${n} <https://${n}.example/>`);
    for (const p of [a, b]) expect(p.bookmarks.shape('1')).toEqual(expected);
    await expectStable(a, b);
  });

  it('a first sync removes the folders that matching emptied, and no others', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const work = await a.bookmarks.create({ parentId: '1', title: 'Work' });
    await a.bookmarks.create({ parentId: work.id, title: 'D', url: 'https://d.example/' });
    await a.sync();
    const theirs = await b.bookmarks.create({ parentId: '2', title: 'Old' });
    const nested = await b.bookmarks.create({ parentId: theirs.id, title: 'Work' });
    await b.bookmarks.create({ parentId: nested.id, title: 'D', url: 'https://d.example/' });
    await b.bookmarks.create({ parentId: '2', title: 'Empty already' });
    await settle(b, a);
    for (const p of [a, b]) {
      expect(p.bookmarks.shape('1')).toEqual([{ Work: ['D <https://d.example/>'] }]);
      expect(p.bookmarks.shape('2')).toEqual([{ 'Empty already': [] }]);
    }
    await expectStable(a, b);
  });

  it.each([1, 3, 5])('a first sync stopped after %i changes finishes without duplicating anything', async (changes) => {
    const account = await signupDevice();
    const a = browserProfile(account, 'chrome', 'a');
    const b = browserProfile(await addDevice(account), 'chrome', 'b');
    const names = ['one', 'two', 'three', 'four'];
    const folder = await a.bookmarks.create({ parentId: '1', title: 'Work' });
    for (const n of names) await a.bookmarks.create({ parentId: folder.id, title: n, url: `https://${n}.example/` });
    await a.sync();
    for (const n of names) await b.bookmarks.create({ parentId: '2', title: n, url: `https://${n}.example/` });

    b.stopAfter(changes);
    await expect(b.sync()).rejects.toThrow();
    b.stopAfter(Number.POSITIVE_INFINITY);
    await settle(b, a);
    const expected = [{ Work: names.map((n) => `${n} <https://${n}.example/>`) }];
    for (const p of [a, b]) {
      expect(p.bookmarks.shape('1')).toEqual(expected);
      expect(p.bookmarks.shape('2')).toEqual([]);
    }
    await expectStable(a, b);
  });

  it('a first upload to an empty account, stopped partway, still matches a bookmark another device has', async () => {
    const account = await signupDevice();
    const a = browserProfile(account, 'chrome', 'a');
    const b = browserProfile(await addDevice(account), 'chrome', 'b', undefined, 1);
    const url = 'https://docs.example/';
    await a.bookmarks.create({ parentId: '1', title: 'Docs', url });
    await b.bookmarks.create({ parentId: '3', title: 'Docs', url });

    b.stopAfter(1);
    await expect(b.sync()).rejects.toThrow();
    b.stopAfter(Number.POSITIVE_INFINITY);
    await settle(a, b);
    for (const p of [a, b]) {
      const copies: unknown[] = [];
      for (const root of ['1', '2', '3']) copies.push(...p.bookmarks.shape(root));
      expect(copies).toEqual([`Docs <${url}>`]);
    }
    await expectStable(a, b);
  });

  it('a first upload stopped twice, the second time after others uploaded, still matches a bookmark another device has', async () => {
    const account = await signupDevice();
    const a = browserProfile(account, 'chrome', 'a');
    const b = browserProfile(await addDevice(account), 'chrome', 'b', undefined, 1);
    const url = 'https://docs.example/';
    await a.bookmarks.create({ parentId: '1', title: 'Docs', url });
    await b.bookmarks.create({ parentId: '3', title: 'Docs', url });

    for (const changes of [0, 2]) {
      b.stopAfter(changes);
      await b.sync().catch(() => undefined);
      b.stopAfter(Number.POSITIVE_INFINITY);
    }
    await settle(a, b);
    for (const p of [a, b]) {
      const copies: unknown[] = [];
      for (const root of ['1', '2', '3']) copies.push(...p.bookmarks.shape(root));
      expect(copies).toEqual([`Docs <${url}>`]);
    }
    await expectStable(a, b);
  });

  it('after a first upload to an empty account, later conflicts keep the local edit', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const docs = await a.bookmarks.create({ parentId: '1', title: 'Docs', url: 'https://docs.example/' });
    await a.sync();
    await b.sync();

    await b.bookmarks.update(b.bookmarks.find((n) => n.title === 'Docs')!.id, { title: 'Renamed on B' });
    await b.sync();
    await a.bookmarks.update(docs.id, { title: 'Renamed on A' });
    await settle(a, b);
    for (const p of [a, b]) expect(p.bookmarks.shape('1')).toEqual(['Renamed on A <https://docs.example/>']);
    await expectStable(a, b);
  });

  describe('Chrome with bookmarks in a Google Account', () => {
    const url = (n: string) => `https://${n}.example/`;

    it('neither uploads them nor writes into them', async () => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      const google = b.bookmarks.addAccountStorage();
      await b.bookmarks.create({ parentId: google.toolbar, title: 'private', url: url('private') });
      await b.bookmarks.create({ parentId: google.other, title: 'both', url: url('both') });
      await a.bookmarks.create({ parentId: '1', title: 'both', url: url('both') });
      await settle(a, b);
      expect(a.bookmarks.find((n) => n.url === url('private'))).toBeUndefined();
      expect(b.bookmarks.shape(google.toolbar)).toEqual([`private <${url('private')}>`]);
      expect(b.bookmarks.shape(google.other)).toEqual([`both <${url('both')}>`]);
      expect(b.bookmarks.shape('1')).toEqual([`both <${url('both')}>`]);
      await expectStable(a, b);
    });

    it('says why it cannot sync when there is nowhere on this device to put bookmarks', async () => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      const google = b.bookmarks.addAccountStorage();
      for (const id of ['1', '2', '3']) b.bookmarks.hiddenWhenEmpty.add(id);
      await a.bookmarks.create({ parentId: '1', title: 'one', url: url('one') });
      await a.sync();
      await expect(b.sync()).rejects.toThrow('Google Account');
      expect(b.bookmarks.shape(google.toolbar)).toEqual([]);
    });

    it('deletes nothing elsewhere when synced bookmarks are moved into the Google Account', async () => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      await a.bookmarks.create({ parentId: '1', title: 'one', url: url('one') });
      await settle(a, b);
      const google = b.bookmarks.addAccountStorage();
      await b.bookmarks.move(b.bookmarks.find((n) => n.title === 'one')!.id, { parentId: google.toolbar });
      await settle(b, a);
      expect(a.bookmarks.shape('1')).toEqual([`one <${url('one')}>`]);
      await expectStable(a, b);
    });

    it('does not copy back a bookmark now in the Google Account when it is edited elsewhere', async () => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      await a.bookmarks.create({ parentId: '1', title: 'one', url: url('one') });
      await settle(a, b);
      const google = b.bookmarks.addAccountStorage();
      await b.bookmarks.move(b.bookmarks.find((n) => n.title === 'one')!.id, { parentId: google.toolbar });
      await a.bookmarks.update(a.bookmarks.find((n) => n.title === 'one')!.id, { title: 'renamed' });
      await settle(a, b);
      expect(b.bookmarks.shape('1')).toEqual([]);
      expect(b.bookmarks.shape(google.toolbar)).toEqual([`one <${url('one')}>`]);
      expect(a.bookmarks.shape('1')).toEqual([`renamed <${url('one')}>`]);
      await expectStable(a, b);
    });

    it('still syncs under the older kind of Chrome sync', async () => {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      b.bookmarks.turnOnLegacySync();
      await a.bookmarks.create({ parentId: '1', title: 'one', url: url('one') });
      await settle(a, b);
      expect(b.bookmarks.shape('1')).toEqual([`one <${url('one')}>`]);
    });
  });

  it('keeps a large reorganisation intact when another device syncs between its upload batches', async () => {
    const da = await signupDevice();
    const b = browserProfile(await addDevice(da), 'chrome', 'b');
    let between: (() => Promise<unknown>) | undefined;
    const api: RecordApi = {
      getRecords: (...args) => da.client.getRecords(...args),
      uploadRecords: async (...args) => {
        const result = await da.client.uploadRecords(...args);
        await between?.();
        return result;
      },
    };
    const a = browserProfile(da, 'chrome', 'a', api, 3);
    const folders: string[] = [];
    for (let f = 0; f < 3; f++) {
      const folder = await a.bookmarks.create({ parentId: '1', title: `F${f}` });
      folders.push(folder.id);
      for (let i = 0; i < 5; i++) {
        await a.bookmarks.create({ parentId: folder.id, title: `${f}-${i}`, url: `https://${f}-${i}.example/` });
      }
    }
    await settle(a, b);

    const idOf = (title: string) => a.bookmarks.find((n) => n.title === title)!.id;
    const kept = await a.bookmarks.create({ parentId: '2', title: 'G' });
    for (let i = 0; i < 5; i++) await a.bookmarks.move(idOf(`0-${i}`), { parentId: kept.id });
    await a.bookmarks.move(idOf('F1'), { parentId: kept.id });
    for (let i = 0; i < 5; i++) await a.bookmarks.move(idOf(`2-${i}`), { parentId: folders[1]!, index: 0 });
    await a.bookmarks.removeTree(folders[0]!);
    await a.bookmarks.removeTree(folders[2]!);
    const wanted = [a.bookmarks.shape('1'), a.bookmarks.shape('2')];

    between = () => b.sync();
    // Each batch makes the other device write, so the first syncs may give up on conflicts.
    for (let i = 0; i < 5; i++) await a.sync().catch(() => undefined);
    between = undefined;
    await settle(a, b);
    await settle(a, b);
    expect([a.bookmarks.shape('1'), a.bookmarks.shape('2')]).toEqual(wanted);
    expect([b.bookmarks.shape('1'), b.bookmarks.shape('2')]).toEqual(wanted);
    await expectStable(a, b);
  });

  it('finishes applying a reorganisation that was stopped partway, undoing none of it', async () => {
    for (let changes = 0; changes < 24; changes++) {
      const { a, b } = await twoProfiles('chrome', 'chrome');
      const work = await a.bookmarks.create({ parentId: '1', title: 'Work' });
      const spare = await a.bookmarks.create({ parentId: '1', title: 'Spare' });
      for (const [parentId, name] of [
        [work.id, 'one'],
        [work.id, 'two'],
        [spare.id, 'three'],
        [spare.id, 'four'],
      ] as const) {
        await a.bookmarks.create({ parentId, title: name, url: `https://${name}.example/` });
      }
      await settle(a, b);

      const idOf = (title: string) => a.bookmarks.find((n) => n.title === title)!.id;
      await a.bookmarks.update(work.id, { title: 'Projects' });
      await a.bookmarks.move(work.id, { parentId: '2' });
      await a.bookmarks.move(idOf('one'), { parentId: spare.id, index: 0 });
      await a.bookmarks.move(idOf('three'), { parentId: work.id, index: 0 });
      await a.bookmarks.update(idOf('two'), { title: 'deux' });
      await a.bookmarks.move(idOf('deux'), { parentId: '1' });
      await a.sync();
      const wanted = [a.bookmarks.shape('1'), a.bookmarks.shape('2')];

      b.stopAfter(changes);
      await b.sync().catch(() => undefined);
      b.stopAfter(Number.POSITIVE_INFINITY);
      await settle(a, b);
      expect([a.bookmarks.shape('1'), a.bookmarks.shape('2')], `stopped after ${changes}`).toEqual(wanted);
      expect([b.bookmarks.shape('1'), b.bookmarks.shape('2')], `stopped after ${changes}`).toEqual(wanted);
      await expectStable(a, b);
    }
  }, 30_000);

  it('a bookmark deleted after a sync was stopped while adding it stays deleted, on its own or in a folder', async () => {
    for (let changes = 0; changes < 8; changes++) {
      const { a, b } = await twoProfiles('chrome', 'firefox');
      await settle(a, b);
      const folder = await a.bookmarks.create({ parentId: '1', title: 'Folder' });
      for (const [parentId, name] of [
        ['1', 'one'],
        [folder.id, 'two'],
        [folder.id, 'three'],
      ] as const) {
        await a.bookmarks.create({ parentId, title: name, url: `https://${name}.example/` });
      }
      await a.sync();

      b.stopAfter(changes);
      await b.sync().catch(() => undefined);
      b.stopAfter(Number.POSITIVE_INFINITY);
      const arrived = ['one', 'two', 'three'].filter((name) => b.bookmarks.find((n) => n.title === name));
      for (const name of arrived) await b.bookmarks.remove(b.bookmarks.find((n) => n.title === name)!.id);
      await settle(a, b);
      for (const [p, name] of [a, b].flatMap((p) => ['one', 'two', 'three'].map((name) => [p, name] as const))) {
        const there = p.bookmarks.find((n) => n.title === name) !== undefined;
        expect(there, `${name}, stopped after ${changes}`).toBe(!arrived.includes(name));
      }
      await expectStable(a, b);
    }
  }, 30_000);

  it('a bookmark added right before the browser was killed, too soon to be noted, is not added twice', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    await settle(a, b);
    await a.bookmarks.create({ parentId: '1', title: 'one', url: 'https://one.example/' });
    await a.sync();
    b.stopAfter(0, { unnoted: true });
    await b.sync().catch(() => undefined);
    b.stopAfter(Number.POSITIVE_INFINITY);
    expect(b.bookmarks.find((n) => n.title === 'one')).toBeDefined();
    await settle(a, b);
    for (const p of [a, b]) expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toHaveLength(1);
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
      // The account's order comes first; what only this device had follows.
      'Moved <https://moved.example/>',
      'While off <https://off.example/>',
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

  it('does not bring back a bookmark deleted here when a full pull lists it unchanged', async () => {
    const { a, b } = await twoProfiles('chrome', 'firefox');
    const x = await a.bookmarks.create({
      parentId: a.bookmarks.root('toolbar'),
      title: 'X',
      url: 'https://x.example/',
    });
    await settle(a, b);
    await a.bookmarks.remove(x.id);
    a.rereadAll();
    await settle(a, b);
    for (const p of [a, b]) expect(p.bookmarks.shape(p.bookmarks.root('toolbar'))).toEqual([]);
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

  it('forgets a bookmark it had only staged when a re-read no longer finds it', async () => {
    const da = await signupDevice();
    const db = await addDevice(da);
    const server = forgettingTombstones(db.client);
    let reads = Number.POSITIVE_INFINITY;
    const api: RecordApi = {
      ...server.api,
      getRecords: async (collection, query) => {
        if (reads-- === 0) throw new Error('offline');
        return server.api.getRecords(collection, { ...query, limit: 1 });
      },
    };
    const a = browserProfile(da, 'chrome', 'a');
    const b = browserProfile(db, 'chrome', 'b', api);
    const gone = await a.bookmarks.create({ parentId: '1', title: 'Gone', url: 'https://gone.example/' });
    await a.bookmarks.create({ parentId: '1', title: 'Keep', url: 'https://keep.example/' });
    await a.sync();

    // B reads all but the last page, so nothing is merged yet.
    const { records } = await da.client.getRecords('bookmarks', { since: 0 });
    reads = records.length - 1;
    await expect(b.sync()).rejects.toThrow('offline');
    reads = Number.POSITIVE_INFINITY;

    // A deletes one of them, and the server purges the tombstone before B comes back.
    await a.bookmarks.remove(gone.id);
    await a.sync();
    server.forget();
    await settle(b, a);

    for (const p of [a, b]) expect(p.bookmarks.shape('1')).toEqual(['Keep <https://keep.example/>']);
    await expectStable(a, b);
  });

  it('notices a restore that lands while a re-read is unfinished, and deletes nothing', async () => {
    const da = await signupDevice();
    const forgetful = forgettingTombstones(da.client);
    const server = restorableServer(forgetful.api);
    let reads = Number.POSITIVE_INFINITY;
    const api: RecordApi = {
      ...server.api,
      getRecords: async (collection, query) => {
        if (reads-- === 0) throw new Error('offline');
        return server.api.getRecords(collection, query);
      },
    };
    const a = browserProfile(da, 'chrome', 'a', api);
    await a.bookmarks.create({ parentId: '1', title: 'Old', url: 'https://old.example/' });
    await a.sync();
    const backup = a.readUpTo();
    await a.bookmarks.create({ parentId: '1', title: 'Late', url: 'https://late.example/' });
    await a.sync();
    const lost = a.readUpTo();

    // Purged tombstones send A back to the start, and the connection drops there.
    await da.client.uploadRecords('bookmarks', [
      { id: 'other-device', schema: 1, deleted: true, payload: new Uint8Array(), ttl_secs: null },
    ]);
    forgetful.forget();
    reads = 1;
    await expect(a.sync()).rejects.toThrow('offline');
    reads = Number.POSITIVE_INFINITY;

    server.restore(backup, lost);
    await a.sync();
    expect(a.bookmarks.shape('1')).toEqual(['Old <https://old.example/>', 'Late <https://late.example/>']);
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
