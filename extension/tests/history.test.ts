import { describe, expect, it } from 'vitest';

import type { AccountManager } from '@/background/account';
import { BrowseCache } from '@/background/browse';
import { Syncer } from '@/background/sync';
import {
  EchoGuard,
  HISTORY_WINDOW_MS,
  HistoryCollection,
  type HistoryApi,
  HistoryTracker,
  historyWindowMs,
  parseHistoryRecord,
} from '@/collections/history';
import { encodeJson } from '@/lib/bytes';
import { cursorsItem } from '@/lib/storage';
import { openUbsDb } from '@/lib/db';
import { createHistoryStore } from '@/lib/history-store';
import { HistoryQueueKey, type QueueKeyPair, type QueueOpener } from '@/lib/history-queue-key';
import { type RecordApi, SyncEngine } from '@/sync/engine';

import { type TestDevice, addDevice, memoryCursors, memoryItem, restorableServer, signupDevice } from './helpers';

const NOW = Date.now();
const MIN = 60_000;
const DAY = 24 * 60 * MIN;

/** In-memory `browser.history`. Like Chrome, it can be told to ignore visitTime. */
class FakeHistory implements HistoryApi {
  readonly visits = new Map<string, number[]>();
  readonly titles = new Map<string, string>();
  /** Like the browser, writes fire history events (wired to the tracker). */
  events = {
    onVisited: async (_item: { url: string; title?: string }) => undefined as unknown,
    onVisitRemoved: async (_removal: { allHistory: boolean; urls: string[] }) => undefined as unknown,
  };

  constructor(
    private readonly canSetVisitTime: boolean,
    private readonly clock: () => number = () => NOW,
  ) {}

  /** A real visit by the user. */
  visit(url: string, time: number, title = url): void {
    this.visits.set(url, [...(this.visits.get(url) ?? []), time]);
    this.titles.set(url, title);
  }

  /** Like the browser, most recently visited first. */
  async search(_query: { text: string; startTime: number; maxResults: number }) {
    return [...this.visits]
      .map(([url, times]) => ({ url, title: this.titles.get(url), lastVisitTime: Math.max(...times) }))
      .sort((a, b) => b.lastVisitTime - a.lastVisitTime);
  }

  async getVisits({ url }: { url: string }) {
    return (this.visits.get(url) ?? []).map((visitTime) => ({ visitTime }));
  }

  async addUrl({ url, title, visitTime }: { url: string; title?: string; visitTime?: number }) {
    const time = this.canSetVisitTime && visitTime !== undefined ? visitTime : this.clock();
    this.visit(url, time, title ?? this.titles.get(url) ?? url);
    await this.events.onVisited({ url, title });
  }

  async deleteUrl({ url }: { url: string }) {
    this.visits.delete(url);
    await this.events.onVisitRemoved({ allHistory: false, urls: [url] });
  }
}

/** A simulated browser profile: its own history, IndexedDB, cursors and engine. */
/** A queue key of the device's own, as each browser profile has; ready before the first visit. */
function queueKeyFor(device: TestDevice) {
  const key = new HistoryQueueKey(memoryItem<QueueKeyPair | null>(null));
  const ready = key.ensure(device.key);
  const opener = ready.then(() => key.opener(device.key));
  return {
    sealer: { seal: async (plain: Uint8Array) => (await ready, key.seal(plain)) },
    opener: { open: async (entry) => (await opener).open(entry) } satisfies QueueOpener,
  };
}

function browserDevice(
  device: TestDevice,
  kind: 'firefox' | 'chrome',
  name: string,
  api: RecordApi = device.client,
  windowMs = HISTORY_WINDOW_MS,
) {
  const history = new FakeHistory(kind === 'firefox', () => NOW + 30 * MIN);
  const queue = queueKeyFor(device);
  const store = createHistoryStore(`test-${name}-${crypto.randomUUID()}`, queue.sealer);
  const keys = device.key.collection('history');
  const cursors = memoryCursors();
  /** What lives in memory, made anew each time the extension starts. */
  const start = () => {
    const guard = new EchoGuard();
    const tracker = new HistoryTracker(store, guard);
    history.events = { onVisited: (item) => tracker.visited(item), onVisitRemoved: (r) => tracker.removed(r) };
    const engine = new SyncEngine(api, device.key, cursors, {}, `${name}-${crypto.randomUUID()}`);
    const collection = new HistoryCollection({
      history,
      store,
      opener: queue.opener,
      recordId: (url) => keys.recordId(url),
      guard,
      canSetVisitTime: kind === 'firefox',
      windowMs,
      queueAll: () => tracker.importExisting((q) => history.search(q), windowMs, NOW),
      now: () => NOW,
    });
    return { tracker, engine, collection };
  };
  let running = start();
  return {
    history,
    store,
    get tracker() {
      return running.tracker;
    },
    get collection() {
      return running.collection;
    },
    async visit(url: string, time: number, title = url) {
      history.visit(url, time, title);
      return running.tracker.visited({ url, title });
    },
    /** The person deletes a page from the browser's history. */
    remove: (url: string) => history.deleteUrl({ url }),
    sync: () => running.engine.sync(running.collection),
    /** Syncs, and stops the extension for good once the browser has carried out its next `call`. */
    async stopDuringSync(call: 'addUrl' | 'deleteUrl') {
      const real = history[call].bind(history) as (details: { url: string }) => Promise<void>;
      let stopped!: () => void;
      const reached = new Promise<void>((resolve) => (stopped = resolve));
      history[call] = async (details: { url: string }) => {
        await real(details);
        stopped();
        await new Promise<never>(() => undefined);
      };
      void running.engine.sync(running.collection);
      await reached;
      Reflect.deleteProperty(history, call);
      running = start();
    },
    readUpTo: () => cursors.all.get('history')?.lastModified ?? 0,
  };
}

async function twoDevices(kindA: 'firefox' | 'chrome', kindB: 'firefox' | 'chrome') {
  const a = await signupDevice();
  const b = await addDevice(a);
  return { a: browserDevice(a, kindA, 'a'), b: browserDevice(b, kindB, 'b') };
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
    const a = browserDevice(da, 'firefox', 'a', serverA.api);
    const b = browserDevice(db, 'firefox', 'b', serverB.api);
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
    const dev = browserDevice(a, 'firefox', 'year', a.client, year);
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
    const dev = browserDevice(a, 'firefox', 'import');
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
    const dev = browserDevice(a, 'firefox', 'order');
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
    const b = browserDevice(await addDevice(a), 'firefox', 'b');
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
    const text = new TextDecoder().decode(raw[0]!.ct);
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
    expect(await store.getMirror('id-a')).toBeUndefined();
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
    expect(parseHistoryRecord({ url: 'https://a.example/', deleted: true })).toMatchObject({ deleted: true });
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
    const a = browserDevice(da, 'firefox', 'a', da.client, 365 * DAY);
    const b = browserDevice(await addDevice(da), 'chrome', 'b');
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
    const { a, b } = await twoDevices('firefox', 'chrome');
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
});
