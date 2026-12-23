// What syncing costs this device, counted rather than timed: IndexedDB transactions (each about as
// slow as a batch of hundreds of writes) and calls to the browser. The server's side of this is
// `crates/ubs-server/tests/cost.rs`.
import fc from 'fast-check';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { planMoves } from '@/collections/bookmarks';

import { browserProfile } from './bookmark-profile';
import { addDevice, signupDevice } from './helpers';
import { browserDevice } from './history-profile';

const N = 300;
const MIN = 60_000;

let transactions = 0;
beforeEach(() => {
  transactions = 0;
  const real = IDBDatabase.prototype.transaction;
  vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
    transactions += 1;
    return real.apply(this, args);
  });
});
afterEach(() => {
  vi.restoreAllMocks();
});

async function cost(run: () => Promise<unknown>): Promise<number> {
  const before = transactions;
  await run();
  return transactions - before;
}

describe('bookmark sync', () => {
  it('uploads, and reads again what it already has, without a transaction per bookmark', async () => {
    const a = browserProfile(await signupDevice(), 'chrome', 'cost-a');
    for (let i = 0; i < N; i++) {
      await a.bookmarks.create({ parentId: '1', title: `b${i}`, url: `https://b${i}.example/` });
    }
    expect(await cost(() => a.sync())).toBeLessThan(40);
    a.rereadAll();
    expect(await cost(() => a.sync())).toBeLessThan(40);
  });

  it('takes one move to follow one bookmark dragged to the other end of a folder', async () => {
    const first = await signupDevice();
    const a = browserProfile(first, 'chrome', 'cost-move-a');
    const b = browserProfile(await addDevice(first), 'firefox', 'cost-move-b');
    for (let i = 0; i < 40; i++) {
      await a.bookmarks.create({ parentId: '1', title: `b${i}`, url: `https://b${i}.example/` });
    }
    await a.sync();
    await b.sync();
    const toolbar = b.bookmarks.root('toolbar');
    const move = vi.spyOn(b.bookmarks, 'move');
    for (const index of [40, 0]) {
      const dragged = (await a.bookmarks.getChildren('1'))[index === 0 ? 39 : 0]!;
      await a.bookmarks.move(dragged.id, { parentId: '1', index });
      await a.sync();
      move.mockClear();
      await b.sync();
      expect(b.bookmarks.shape(toolbar)).toEqual(a.bookmarks.shape('1'));
      expect(move).toHaveBeenCalledTimes(1);
    }
  });
});

describe('planMoves', () => {
  /** Carries out the moves as Chrome or Firefox would (see `FakeBookmarks.move`). */
  function carryOut(current: string[], moves: ReturnType<typeof planMoves>, chrome: boolean): string[] {
    const list = [...current];
    for (const { id, index } of moves) {
      const from = list.indexOf(id);
      list.splice(from, 1);
      let to = index ?? list.length;
      if (chrome && index !== undefined && index > from) to -= 1;
      list.splice(to, 0, id);
    }
    return list;
  }

  it('puts any order into any other in both browsers, never in more moves than one per item out of place', () => {
    const orders = fc.uniqueArray(fc.integer({ min: 0, max: 30 }).map(String), { maxLength: 14 }).chain((current) =>
      fc.record({
        current: fc.constant(current),
        // Some of the folder's items, in any order.
        wanted: fc.shuffledSubarray(current),
      }),
    );
    fc.assert(
      fc.property(orders, ({ current, wanted }) => {
        const moves = planMoves(current, wanted);
        const rest = current.filter((id) => !wanted.includes(id));
        expect(carryOut(current, moves, true)).toEqual([...wanted, ...rest]);
        expect(carryOut(current, moves, false)).toEqual([...wanted, ...rest]);
        // The plain way: each item in turn is moved up to its place.
        const list = [...current];
        let plain = 0;
        wanted.forEach((id, i) => {
          const at = list.indexOf(id);
          if (at === i) return;
          plain += 1;
          list.splice(at, 1);
          list.splice(i, 0, id);
        });
        expect(moves.length).toBeLessThanOrEqual(plain);
      }),
      { numRuns: 2000 },
    );
  });
});

describe('history sync', () => {
  const NOW = Date.now();

  it('queues, uploads and receives pages without a transaction per page', async () => {
    const first = await signupDevice();
    const a = browserDevice(first, 'firefox', 'cost-ha');
    const b = browserDevice(await addDevice(first), 'firefox', 'cost-hb');
    for (let i = 0; i < N; i++) a.history.visit(`https://p${i}.example/`, NOW - i * MIN);
    expect(await cost(() => a.tracker.importExisting((q) => a.history.search(q)))).toBeLessThan(5);
    expect(await cost(() => a.sync())).toBeLessThan(30);
    expect(await cost(() => b.sync())).toBeLessThan(30);
    expect(b.history.visits.size).toBe(N);
  });

  it('applies deletions without opening every unfinished change for each', async () => {
    const first = await signupDevice();
    const a = browserDevice(first, 'firefox', 'cost-da');
    const b = browserDevice(await addDevice(first), 'firefox', 'cost-db');
    const urls = Array.from({ length: 50 }, (_, i) => `https://p${i}.example/`);
    for (const [i, url] of urls.entries()) await a.visit(url, NOW - 60 * MIN - i * MIN);
    await a.sync();
    await b.sync();
    // Changes to other pages the extension was stopped in, now only waiting to be uploaded.
    for (let i = 0; i < 50; i++) {
      await b.store.putUnfinished(`other${i}`, {
        url: `https://o${i}.example/`,
        visits: [NOW],
        at: NOW,
        uploadOnly: true,
      });
    }
    for (const url of urls) await a.remove(url);
    await a.sync();
    const decrypt = vi.spyOn(crypto.subtle, 'decrypt');
    await b.sync();
    expect(b.history.visits.size).toBe(0);
    // Each of the two times a sync looks for interrupted changes opens the 50, and an upload once more.
    expect(decrypt.mock.calls.length).toBeLessThan(400);
  });
});
