// Records sent along with the news of a change (`sync/offers.ts`): whichever of them arrive, in
// whatever order, a device ends up with exactly what the server holds.
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import type { RecordChange } from '@/api/client';
import { Offers } from '@/sync/offers';
import { SyncEngine } from '@/sync/engine';

import { MemoryCollection, type TestDevice, addDevice, memoryCursors, signupDevice } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 100);
const SEED = process.env.UBS_PROPERTY_SEED ? Number(process.env.UBS_PROPERTY_SEED) : undefined;

/** Counts `b`'s pulls. */
function counting(b: TestDevice) {
  const calls = { pulls: 0 };
  const api = {
    getRecords: (...args: Parameters<typeof b.client.getRecords>) => {
      calls.pulls += 1;
      return b.client.getRecords(...args);
    },
    uploadRecords: (...args: Parameters<typeof b.client.uploadRecords>) => b.client.uploadRecords(...args),
  };
  return { calls, api };
}

/** Writes as `a`, and gives the change the server sends along (as `small_changes_come_with_their_records` checks). */
async function write(
  a: TestDevice,
  name: string,
  records: Array<{ id: string; data: unknown }>,
): Promise<RecordChange> {
  const since = (await a.client.getRecords(name, { since: 0, limit: 1 })).last_modified;
  const keys = a.key.collection(name);
  await a.client.uploadRecords(
    name,
    records.map((r) => ({
      id: r.id,
      schema: 1,
      deleted: r.data === null,
      payload:
        r.data === null ? new Uint8Array() : keys.encrypt(r.id, 1, new TextEncoder().encode(JSON.stringify(r.data))),
      ttl_secs: null,
    })),
  );
  keys.free();
  return { collection: name, since, page: await a.client.getRecords(name, { since }) };
}

const latest = (c: MemoryCollection) => {
  const state = new Map<string, unknown>();
  for (const r of c.received) {
    if (r.deleted) state.delete(r.id);
    else state.set(r.id, r.data);
  }
  return Object.fromEntries(state);
};

describe('records sent along with a change', () => {
  it('take the place of a pull, also when several arrive before the sync', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const { calls, api } = counting(b);
    const engine = new SyncEngine(api, b.key, memoryCursors(), {}, crypto.randomUUID());
    const c = new MemoryCollection('history');
    await write(a, 'history', [{ id: 'first', data: 0 }]);
    await engine.sync(c);
    calls.pulls = 0;
    const offers = new Offers();
    offers.add(await write(a, 'history', [{ id: 'x', data: 1 }]));
    offers.add(await write(a, 'history', [{ id: 'x', data: null }]));
    offers.add(await write(a, 'history', [{ id: 'y', data: 2 }]));
    await engine.sync(c, { offered: offers.take('history') });
    expect(latest(c)).toEqual({ first: 0, y: 2 });
    expect(calls.pulls).toBe(0);
    // It has read this far: its own change goes up without a conflict, and nothing is left to pull.
    c.pending = [{ id: 'z', data: 3 }];
    expect(await engine.sync(c, { uploadFirst: true })).toMatchObject({ conflicts: 0, uploaded: 1 });
    expect((await engine.sync(c)).downloaded).toBe(0);
  });

  it('are ignored after a restore, which only a pull can sort out', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const { calls, api } = counting(b);
    const cursors = memoryCursors();
    const engine = new SyncEngine(api, b.key, cursors, {}, crypto.randomUUID());
    const c = new MemoryCollection('history');
    await write(a, 'history', [{ id: 'first', data: 0 }]);
    await engine.sync(c);
    calls.pulls = 0;
    const change = await write(a, 'history', [{ id: 'x', data: 1 }]);
    await engine.sync(c, { offered: { ...change, page: { ...change.page, epoch: 'another' } } });
    expect(calls.pulls).toBe(1);
    expect(latest(c)).toEqual({ first: 0, x: 1 });
  });

  it('whatever arrives, the device ends with what the server has', async () => {
    let without = 0;
    const step = fc.record({
      id: fc.constantFrom('p', 'q', 'r'),
      data: fc.option(fc.nat(99), { nil: null }),
      /** What becomes of the news: records, only the news, or nothing, as when the connection was down. */
      news: fc.oneof({ weight: 8, arbitrary: fc.constant('records') }, fc.constantFrom('announced', 'lost')),
      late: fc.nat(5).map((n) => n === 0),
      own: fc.nat(3).map((n) => n === 0),
      sync: fc.boolean(),
    });
    await fc.assert(
      fc.asyncProperty(fc.array(step, { minLength: 1, maxLength: 12, size: 'max' }), async (steps) => {
        const a = await signupDevice();
        const b = await addDevice(a);
        const { calls, api } = counting(b);
        const engine = new SyncEngine(api, b.key, memoryCursors(), {}, crypto.randomUUID());
        const c = new MemoryCollection('history');
        // With something to read, or the first news would always need a pull.
        await write(a, 'history', [{ id: 'first', data: 0 }]);
        await engine.sync(c);
        const offers = new Offers();
        let late: RecordChange | undefined;
        let heard = false;
        const sync = async () => {
          if (!heard) return;
          heard = false;
          calls.pulls = 0;
          await engine.sync(c, { offered: offers.take('history') });
          if (calls.pulls === 0) without += 1;
          const { records, last_modified } = await a.client.getRecords('history', { since: 0 });
          // Never behind what was announced: everything written so far is here.
          const cursor = await engine.sync(c);
          expect(cursor.downloaded, JSON.stringify({ last_modified, records: records.length })).toBe(0);
        };
        let missed = false;
        for (const s of steps) {
          const change = await write(a, 'history', [{ id: s.id, data: s.data }]);
          if (s.own) c.pending = [{ id: 'own', data: s.data ?? 0 }];
          if (s.news === 'lost') missed = true;
          else {
            heard = true;
            missed = false;
            if (s.news === 'announced') offers.announced('history');
            else if (s.late && late === undefined) {
              late = change; // overtaken by the next one
              heard = false;
              missed = true;
            } else offers.add(change);
            if (late && late !== change) {
              offers.add(late);
              late = undefined;
            }
          }
          if (s.sync && !missed) await sync();
        }
        await engine.sync(c);
        const written = Object.fromEntries(steps.map((s) => [s.id, s.data]));
        const live = Object.fromEntries(Object.entries(written).filter(([, data]) => data !== null));
        const { own: _, first: _first, ...mine } = latest(c);
        expect(mine).toEqual(live);
      }),
      { numRuns: RUNS, ...(SEED !== undefined && { seed: SEED }) },
    );
    if (SEED === undefined) expect(without, 'no sync ever did without a pull').toBeGreaterThan(0);
  }, 600_000);
});
