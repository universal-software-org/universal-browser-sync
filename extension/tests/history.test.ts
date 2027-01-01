import { describe, expect, it } from 'vitest';

import type { AccountManager } from '@/background/account';
import { BrowseCache } from '@/background/browse';
import { Syncer } from '@/background/sync';
import { EchoGuard, HISTORY_WINDOW_MS, historyWindowMs, parseHistoryRecord } from '@/collections/history';
import { encodeJson } from '@/lib/bytes';
import { cursorsItem } from '@/lib/storage';
import { openUbsDb } from '@/lib/db';
import { createHistoryStore } from '@/lib/history-store';
import { HistoryQueueKey, type QueueKeyPair, type QueueOpener } from '@/lib/history-queue-key';
import { type RecordApi, SyncEngine } from '@/sync/engine';

import { queueKeyFor, browserDevice, type ProfileOptions } from './history-profile';
import { type TestDevice, addDevice, memoryCursors, memoryItem, restorableServer, signupDevice } from './helpers';

const NOW = Date.now();
const MIN = 60_000;
const DAY = 24 * 60 * MIN;

/** A profile whose clock stands still; Chrome stamps the visits it adds half an hour ahead of it. */
function profile(device: TestDevice, kind: 'firefox' | 'chrome', name: string, options: ProfileOptions = {}) {
  return browserDevice(device, kind, name, { now: () => NOW, stamp: () => NOW + 30 * MIN, ...options });
}

async function twoDevices(kindA: 'firefox' | 'chrome', kindB: 'firefox' | 'chrome') {
  const a = await signupDevice();
  const b = await addDevice(a);
  return { a: profile(a, kindA, 'a'), b: profile(b, kindB, 'b') };
}

describe('history expiry', () => {
  it('does not depend on when a page was last visited', async () => {
    const { a } = await twoDevices('firefox', 'chrome');
    await a.visit('https://old.example/', NOW - 80 * 24 * 60 * MIN);
    await a.visit('https://new.example/', NOW - MIN);
    const out = await a.collection.collectOutgoing();
    expect(out).toHaveLength(2);
    // The server stores the expiry in plaintext, so it must not encode the visit time.
    expect(out.map((o) => o.ttlSecs)).toEqual([HISTORY_WINDOW_MS / 1000, HISTORY_WINDOW_MS / 1000]);
  });
});

describe('history sync through the real server', () => {
  it('replays visits at their real times on Firefox', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit('https://news.example/', NOW - 10 * MIN, 'News');
    await a.visit('https://news.example/', NOW - 5 * MIN, 'News');
    expect(await a.sync()).toMatchObject({ uploaded: 1 });

    expect(await b.sync()).toMatchObject({ downloaded: 1 });
    expect(b.history.visits.get('https://news.example/')).toEqual([NOW - 5 * MIN, NOW - 10 * MIN]);
    expect(b.history.titles.get('https://news.example/')).toBe('News');
    // The history events B's own inserts fired were swallowed, so nothing echoes back.
    expect(await b.store.countDirty()).toBe(0);
    expect(await b.sync()).toMatchObject({ uploaded: 0 });
    // A real visit right afterwards still counts.
    expect(await b.visit('https://news.example/', NOW - MIN)).toBe(true);
  });

  it('adds a URL once on Chrome, and never uploads that synthetic visit', async () => {
    const { a, b } = await twoDevices('firefox', 'chrome');
    await a.visit('https://docs.example/', NOW - 60 * MIN);
    await a.sync();

    await b.sync();
    // Chrome can't backdate: one visit, stamped at sync time.
    expect(b.history.visits.get('https://docs.example/')).toEqual([NOW + 30 * MIN]);
    await b.sync();
    expect(b.history.visits.get('https://docs.example/')).toHaveLength(1);

    // A real visit on Chrome later merges with A's visit, without the synthetic one.
    await b.visit('https://docs.example/', NOW - 1 * MIN);
    await b.sync();
    await a.sync();
    expect(a.history.visits.get('https://docs.example/')).toEqual([NOW - 60 * MIN, NOW - 1 * MIN]);
  });

  it('merges visits made independently on two devices', async () => {
    const { a, b } = await twoDevices('firefox', 'chrome');
    await a.visit('https://shared.example/', NOW - 30 * MIN);
    await b.visit('https://shared.example/', NOW - 20 * MIN);
    await a.sync();
    await b.sync(); // pulls A's record first, then uploads the union
    await a.sync();
    expect(a.history.visits.get('https://shared.example/')?.sort()).toEqual([NOW - 30 * MIN, NOW - 20 * MIN]);
  });

  it('propagates deleting a URL, but not clearing all history', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit('https://secret.example/', NOW - MIN);
    await a.visit('https://keep.example/', NOW - MIN);
    await a.sync();
    await b.sync();
    expect(b.history.visits.has('https://secret.example/')).toBe(true);

    a.history.visits.delete('https://secret.example/');
    expect(await a.tracker.removed({ allHistory: false, urls: ['https://secret.example/'] })).toBe(true);
    expect(await a.tracker.removed({ allHistory: true })).toBe(false);
    await a.sync();
    await b.sync();
    expect(b.history.visits.has('https://secret.example/')).toBe(false);
    expect(b.history.visits.has('https://keep.example/')).toBe(true);
  });

  it('keeps only the visits made after another device deleted the page', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit('https://again.example/', NOW - 60 * MIN);
    await a.sync();
    await b.sync();

    // B visits again before it hears of the deletion; A's old visit must not come back.
    const later = Date.now() + 10 * MIN;
    a.history.visits.delete('https://again.example/');
    await a.tracker.removed({ allHistory: false, urls: ['https://again.example/'] });
    await a.sync();
    b.history.visits.set('https://again.example/', [NOW - 60 * MIN, later]);
    await b.sync();
    expect(b.history.visits.get('https://again.example/')).toEqual([later]);
    await b.tracker.visited({ url: 'https://again.example/', title: 'again' });
    await b.sync();
    await a.sync();
    expect(a.history.visits.get('https://again.example/')).toEqual([later]);
  });

  it('keeps visits older than 90 days out of uploads and inserts', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit('https://old.example/', NOW - HISTORY_WINDOW_MS - MIN);
    await a.visit('https://old.example/', NOW - MIN);
    await a.sync();
    await b.sync();
    expect(b.history.visits.get('https://old.example/')).toEqual([NOW - MIN]);
  });

  it('uploads again what a restore from an older backup lost', async () => {
    const da = await signupDevice();
    const db = await addDevice(da);
    const serverA = restorableServer(da.client);
    const serverB = restorableServer(db.client);
    const a = profile(da, 'firefox', 'a', { api: serverA.api });
    const b = profile(db, 'firefox', 'b', { api: serverB.api });
    await a.visit('https://early.example/', NOW - 60 * MIN);
    await a.sync();
    const backup = a.readUpTo();

    await a.visit('https://early.example/', NOW - 30 * MIN);
    await a.visit('https://late.example/', NOW - 20 * MIN);
    await a.sync();
    serverA.restore(backup, a.readUpTo());
    serverB.restore(backup, a.readUpTo());

    await a.sync();
    await b.sync();
    expect(b.history.visits.get('https://early.example/')?.sort()).toEqual([NOW - 60 * MIN, NOW - 30 * MIN]);
    expect(b.history.visits.get('https://late.example/')).toEqual([NOW - 20 * MIN]);
    expect(await a.sync()).toMatchObject({ uploaded: 0, downloaded: 0 });
  });

  it('syncs as far back as the server keeps records, but 90 days at most on Chrome', () => {
    expect(historyWindowMs(90, true)).toBe(HISTORY_WINDOW_MS);
    expect(historyWindowMs(365, true)).toBe(365 * DAY);
    expect(historyWindowMs(365, false)).toBe(HISTORY_WINDOW_MS);
    expect(historyWindowMs(30, false)).toBe(30 * DAY);
  });

  it('uploads and imports older visits under a longer window', async () => {
    const a = await signupDevice();
    const year = 365 * DAY;
    const dev = profile(a, 'firefox', 'year', { windowMs: year });
    dev.history.visit('https://old.example/', NOW - 200 * DAY);
    const queued = await dev.tracker.importExisting(
      async (q) => {
        expect(q.startTime).toBe(NOW - year);
        return [{ url: 'https://old.example/' }];
      },
      year,
      NOW,
    );
    expect(queued).toBe(1);
    const out = await dev.collection.collectOutgoing();
    expect(out.map((o) => o.ttlSecs)).toEqual([year / 1000]);
  });

  it('queues existing local history on first sync', async () => {
    const a = await signupDevice();
    const dev = profile(a, 'firefox', 'import');
    const queued = await dev.tracker.importExisting(
      async (q) => {
        expect(q.startTime).toBe(NOW - HISTORY_WINDOW_MS);
        dev.history.visit('https://one.example/', NOW - MIN);
        dev.history.visit('https://two.example/', NOW - MIN);
        return [{ url: 'https://one.example/' }, { url: 'https://two.example/' }, { url: 'about:blank' }];
      },
      HISTORY_WINDOW_MS,
      NOW,
    );
    expect(queued).toBe(2);
    expect(await dev.sync()).toMatchObject({ uploaded: 2 });
  });

  it('uploads existing history least recently visited first, so it lists newest first', async () => {
    const a = await signupDevice();
    const dev = profile(a, 'firefox', 'order');
    // Alphabetical order (the queue's key) is not visit order.
    const visits = {
      'https://a.example/': 3,
      'https://b.example/': 1,
      'https://c.example/': 4,
      'https://d.example/': 2,
    };
    for (const [url, hours] of Object.entries(visits)) dev.history.visit(url, NOW - hours * 60 * MIN);
    await dev.tracker.importExisting((q) => dev.history.search(q), HISTORY_WINDOW_MS, NOW);
    // A visit after the import goes after it.
    await dev.visit('https://c.example/', NOW - MIN);
    await new SyncEngine(a.client, a.key, memoryCursors(), { batchSize: 2 }, 'order').sync(dev.collection);

    const view = await new BrowseCache().history(a.client, a.key);
    expect(view.items.map((i) => i.url)).toEqual([
      'https://c.example/',
      'https://b.example/',
      'https://d.example/',
      'https://a.example/',
    ]);
  });

  it('ignores records whose ID does not match their URL', async () => {
    const a = await signupDevice();
    const b = profile(await addDevice(a), 'firefox', 'b');
    // A confused or hostile client files real.example's visits under other.example's ID.
    const keys = a.key.collection('history');
    const id = keys.recordId('https://other.example/');
    const record = { url: 'https://real.example/', title: 'x', visits: [NOW - MIN] };
    await a.client.uploadRecords('history', [
      { id, schema: 1, deleted: false, payload: keys.encrypt(id, 1, encodeJson(record)), ttl_secs: null },
    ]);
    expect(await b.sync()).toMatchObject({ downloaded: 1 });
    expect(b.history.visits.size).toBe(0);
  });
});

describe('parseHistoryRecord', () => {
  it('drops a visit that rounds to the epoch', () => {
    expect(parseHistoryRecord({ url: 'https://ok.example/', visits: [5e-324, 0.4, 7] })?.visits).toEqual([7]);
  });

  it('keeps a missing title, which is the URL, within the title limit', () => {
    const url = `https://ok.example/${'a'.repeat(3000)}`;
    expect(parseHistoryRecord({ url, visits: [5] })?.title).toHaveLength(300);
  });
});

describe('history dirty tracking', () => {
  it('does not lose a visit that lands while its upload is in flight', async () => {
    const queue = queueKeyFor(await signupDevice());
    const store = createHistoryStore(`test-race-${crypto.randomUUID()}`, queue.sealer);
    await store.markDirty({ url: 'https://x.example/', title: 'X' });
    const [read] = await store.dirty(10, queue.opener);
    await store.markDirty({ url: 'https://x.example/', title: 'X2' }); // a new visit mid-upload
    await store.clearDirty([read!]);
    expect(await store.dirty(10, queue.opener)).toEqual([
      expect.objectContaining({ url: 'https://x.example/', title: 'X2' }),
    ]);
  });

  it('merges marks of one URL, a later visit cancelling an earlier removal', async () => {
    const queue = queueKeyFor(await signupDevice());
    const store = createHistoryStore(`test-merge-${crypto.randomUUID()}`, queue.sealer);
    await store.markDirty({ url: 'https://a.example/', title: 'A' });
    await store.markDirty({ url: 'https://b.example/', removed: true });
    await store.markDirty({ url: 'https://a.example/', removed: true });
    await store.markDirty({ url: 'https://a.example/' });
    const entries = await store.dirty(10, queue.opener);
    // In the order last marked; A keeps its title and is no longer a removal.
    expect(entries.map(({ url, title, removed }) => ({ url, title, removed }))).toEqual([
      { url: 'https://b.example/', title: undefined, removed: true },
      { url: 'https://a.example/', title: 'A', removed: undefined },
    ]);
    await store.clearDirty(entries);
    expect(await store.countDirty()).toBe(0);
  });

  it('keeps no URL or title readable on disk, and queues nothing without a key', async () => {
    const device = await signupDevice();
    const name = `test-sealed-${crypto.randomUUID()}`;
    const queue = queueKeyFor(device);
    const store = createHistoryStore(name, queue.sealer);
    await store.markDirty({ url: 'https://secret.example/page', title: 'Secret title' });
    const raw = await (await openUbsDb(name)).getAll('historyDirty');
    const text = new TextDecoder().decode(raw[0]!.envelope);
    expect(JSON.stringify(raw)).not.toContain('secret');
    expect(text).not.toContain('secret');
    // Another device's key can't open it.
    const other = queueKeyFor(await signupDevice());
    expect(await store.dirty(10, other.opener)).toEqual([]);

    const keyless = createHistoryStore(`test-keyless-${crypto.randomUUID()}`, new HistoryQueueKey(memoryItem(null)));
    expect(await keyless.markDirty({ url: 'https://a.example/' })).toBe(false);
    expect(await keyless.countDirty()).toBe(0);
  });
});

describe('switching history sync off', () => {
  it('forgets the queue, the mirror and where the pull had got to', async () => {
    const device = await signupDevice();
    const queue = queueKeyFor(device);
    const store = createHistoryStore(`test-off-${crypto.randomUUID()}`, queue.sealer);
    await store.markDirty({ url: 'https://a.example/', title: 'A' });
    await store.putMirror('id-a', [NOW]);
    await cursorsItem.setValue({
      history: { since: 5, lastModified: 5, complete: true },
      tabs: { since: 7, lastModified: 7, complete: true },
    });

    await new Syncer({} as AccountManager, 'firefox', store).forgetHistory();
    expect(await store.countDirty()).toBe(0);
    expect(await store.known(['id-a'])).toEqual([{ synthetic: [] }]);
    expect(await cursorsItem.getValue()).toEqual({ tabs: { since: 7, lastModified: 7, complete: true } });
  });
});

describe('parseHistoryRecord', () => {
  it('accepts a valid record and normalizes visits', () => {
    expect(parseHistoryRecord({ url: 'https://a.example/', title: 'A', visits: [1, 3, 2, 3] })).toEqual({
      url: 'https://a.example/',
      title: 'A',
      visits: [3, 2, 1],
    });
  });

  it.each([
    ['unsafe URL', { url: 'javascript:alert(1)', title: 'x', visits: [1] }],
    ['no visits', { url: 'https://a.example/', title: 'x', visits: [] }],
    ['junk visits', { url: 'https://a.example/', title: 'x', visits: ['soon', -1] }],
    ['not an object', 42],
  ])('rejects %s', (_, data) => {
    expect(parseHistoryRecord(data)).toBeNull();
  });

  it('accepts deletions carrying the URL', () => {
    expect(parseHistoryRecord({ url: 'https://a.example/', visits: [], deletedAt: 1 })).toMatchObject({
      deletedAt: 1,
    });
  });
});

describe('EchoGuard', () => {
  it('swallows one event per expected write, then lets real events through', () => {
    const guard = new EchoGuard();
    guard.expect('https://a.example/');
    guard.expect('https://a.example/');
    expect(guard.consume('https://a.example/')).toBe(true);
    expect(guard.consume('https://a.example/')).toBe(true);
    expect(guard.consume('https://a.example/')).toBe(false);
    expect(guard.consume('https://b.example/')).toBe(false);
  });

  it('expires tokens whose event never came', async () => {
    const guard = new EchoGuard(10);
    guard.expect('https://a.example/');
    await new Promise((r) => setTimeout(r, 30));
    expect(guard.consume('https://a.example/')).toBe(false);
  });
});

describe('history deletions and interruptions', () => {
  const url = 'https://again.example/';
  const before = NOW - 60 * MIN;
  /** Firefox and a Chrome that stamps the visits it adds with the extension's own time. */
  async function sameClock() {
    const da = await signupDevice();
    return { a: profile(da, 'firefox', 'a'), b: profile(await addDevice(da), 'chrome', 'b', { stamp: () => NOW }) };
  }
  /** Well after any deletion made while the test runs. */
  const later = NOW + 20 * MIN;

  it('does not bring a deleted visit back when another device visited before the deletion was sent', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit(url, before);
    await a.sync();
    await b.sync();

    await a.remove(url);
    await b.visit(url, later);
    await b.sync();
    for (const p of [a, b, a]) await p.sync();

    for (const p of [a, b]) expect(p.history.visits.get(url)).toEqual([later]);
  });

  it('syncs a visit made on Chrome after another device deleted the page', async () => {
    const { a, b } = await twoDevices('firefox', 'chrome');
    await a.visit(url, before);
    await a.sync();
    await b.sync();

    await a.remove(url);
    await a.sync();
    await b.visit(url, later);
    for (const p of [b, a, b]) await p.sync();

    expect(a.history.visits.get(url)).toEqual([later]);
  });

  it('does not add a page to Chrome whose visits are older than its window', async () => {
    const da = await signupDevice();
    const a = profile(da, 'firefox', 'a', { windowMs: 365 * DAY });
    const b = profile(await addDevice(da), 'chrome', 'b');
    await a.visit(url, NOW - 200 * DAY);
    await a.sync();
    await b.sync();

    expect(b.history.visits.has(url)).toBe(false);
  });

  it('keeps a later visit when the extension stops while applying a deletion', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit(url, before);
    await a.sync();
    await b.sync();

    await a.remove(url);
    await a.sync();
    await b.visit(url, later);
    await b.stopDuringSync('deleteUrl');
    for (const p of [b, a, b]) await p.sync();

    for (const p of [a, b]) expect(p.history.visits.get(url)).toEqual([later]);
  });

  it("never uploads Chrome's stand-in visit, even when the extension stops right after adding it", async () => {
    const { a, b } = await sameClock();
    await a.visit(url, before);
    await a.sync();
    await b.stopDuringSync('addUrl');
    await b.sync();

    const real = NOW - MIN;
    await b.visit(url, real);
    for (const p of [b, a]) await p.sync();

    expect(a.history.visits.get(url)?.toSorted()).toEqual([before, real]);
  });

  it('leaves a page deleted when it was deleted after the extension stopped while adding it', async () => {
    const { a, b } = await twoDevices('firefox', 'chrome');
    await a.visit(url, before);
    await a.sync();
    await b.stopDuringSync('addUrl');

    await b.remove(url);
    for (const p of [b, a]) await p.sync();

    for (const p of [a, b]) expect(p.history.visits.has(url)).toBe(false);
  });

  it('does not upload deleted visits again when the page is visited before the next sync', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit(url, before);
    await a.sync();

    await a.remove(url);
    await a.visit(url, later);
    await a.sync();
    await b.sync();

    expect(b.history.visits.get(url)).toEqual([later]);
  });

  it('uploads a visit made after the extension stopped just before adding a page', async () => {
    const { a, b } = await sameClock();
    await a.visit(url, before);
    await a.sync();
    await b.stopDuringSync('addUrl', false);

    const real = NOW + 20 * MIN;
    await b.visit(url, real);
    for (const p of [b, a]) await p.sync();

    expect(a.history.visits.get(url)?.toSorted()).toEqual([before, real]);
  });

  it('knows its stand-in when it is added only after a stop, and the extension stops again', async () => {
    const da = await signupDevice();
    let clock = NOW;
    const a = profile(da, 'firefox', 'a');
    const b = profile(await addDevice(da), 'chrome', 'b', { now: () => clock, stamp: () => clock });
    await a.visit(url, before);
    await a.sync();
    await b.stopDuringSync('addUrl', false);
    clock += 10 * MIN;
    await b.stopDuringSync('addUrl');

    await b.visit(url, clock + MIN);
    for (const p of [b, a]) await p.sync();

    expect(a.history.visits.get(url)?.toSorted()).toEqual([before, clock + MIN]);
  });

  it('deletes on a device that syncs only after the page has been visited again', async () => {
    const da = await signupDevice();
    const [a, b, c] = [da, await addDevice(da), await addDevice(da)].map((d, i) => profile(d, 'firefox', `d${i}`));
    await a!.visit(url, before);
    for (const p of [a!, b!, c!]) await p.sync();

    await a!.remove(url);
    await a!.sync();
    await b!.sync();
    await b!.visit(url, later);
    await b!.sync();
    await c!.sync();

    expect(c!.history.visits.get(url)).toEqual([later]);
  });

  it('sends a deletion made just before the page was visited again', async () => {
    const { a, b } = await twoDevices('firefox', 'firefox');
    await a.visit(url, before);
    await a.sync();
    await b.sync();

    await a.remove(url);
    await a.visit(url, later);
    await a.sync();
    await b.sync();

    expect(b.history.visits.get(url)).toEqual([later]);
  });

  it("keeps another device's later visit on the server when the deletion is uploaded", async () => {
    const da = await signupDevice();
    const [a, b, c] = [da, await addDevice(da), await addDevice(da)].map((d, i) => profile(d, 'firefox', `d${i}`));
    await a!.visit(url, before);
    await a!.sync();
    await b!.sync();

    await a!.remove(url);
    await b!.visit(url, later);
    await b!.sync();
    await a!.sync();
    await c!.sync();

    expect(c!.history.visits.get(url)).toEqual([later]);
  });

  it('knows its stand-in for a page revisited elsewhere after being deleted here, despite a stop', async () => {
    const da = await signupDevice();
    let clock = NOW;
    const a = profile(da, 'firefox', 'a');
    const b = profile(await addDevice(da), 'chrome', 'b', { now: () => clock, stamp: () => clock });
    await a.visit(url, before);
    await a.sync();
    await b.sync();
    await b.remove(url);

    await a.visit(url, later);
    await a.sync();
    clock = Date.now() + MIN;
    await b.stopDuringSync('addUrl');
    for (const p of [b, a]) await p.sync();

    expect(a.history.visits.get(url)).toEqual([later]);
  });
});
