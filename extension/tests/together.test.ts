// Uploads of several collections in one request (`sync/together.ts`), against the real server.
import { describe, expect, it } from 'vitest';

import { SyncEngine } from '@/sync/engine';
import { Together, type TogetherApi } from '@/sync/together';

import { MemoryCollection, addDevice, memoryCursors, signupDevice } from './helpers';

async function setUp() {
  const a = await signupDevice();
  const b = await addDevice(a);
  const calls: string[] = [];
  let lose = false;
  const api: TogetherApi = {
    getRecords: (...args) => {
      calls.push(`pull ${args[0]}`);
      return a.client.getRecords(...args);
    },
    uploadRecords: (...args) => {
      calls.push(`upload ${args[0]}`);
      return a.client.uploadRecords(...args);
    },
    uploadCollections: async (uploads) => {
      calls.push(`upload ${uploads.map((u) => u.collection).join('+')}`);
      const results = await a.client.uploadCollections(uploads);
      if (lose) throw new TypeError('Failed to fetch');
      return results;
    },
  };
  const cursors = memoryCursors();
  const scope = crypto.randomUUID();
  const one = new MemoryCollection('history');
  const two = new MemoryCollection('bookmarks');
  /** Syncs both at once. */
  const sync = async () => {
    const together = new Together(api, 2);
    const engine = new SyncEngine(together, a.key, cursors, {}, scope);
    calls.length = 0;
    const run = (c: MemoryCollection) => engine.sync(c, { uploadFirst: true }).finally(() => together.finished());
    return Promise.allSettled([run(one), run(two)]);
  };
  const remote = async (name: string) =>
    (await b.client.getRecords(name, { since: 0 })).records.map((r) => r.id).sort();
  await sync(); // the first pull of each
  one.pending = [{ id: 'first', data: 0 }];
  two.pending = [{ id: 'first', data: 0 }];
  await sync();
  return { a, b, one, two, sync, calls, remote, lose: (on: boolean) => (lose = on) };
}

describe('uploads together', () => {
  it('take one request, and one alone goes the usual way', async () => {
    const { one, two, sync, calls, remote } = await setUp();
    one.pending = [{ id: 'x', data: 1 }];
    two.pending = [{ id: 'y', data: 2 }];
    await sync();
    expect(calls).toHaveLength(1);
    expect(calls[0]).toMatch(/^upload (history\+bookmarks|bookmarks\+history)$/);
    expect(await remote('history')).toEqual(['first', 'x']);
    expect(await remote('bookmarks')).toEqual(['first', 'y']);
    // Each has its own cursor: nothing is left to pull or upload.
    await sync();
    expect(calls).toEqual([]);

    one.pending = [{ id: 'z', data: 3 }];
    await sync();
    expect(calls).toEqual(['upload history']);
  });

  it('a conflict in one collection holds up neither', async () => {
    const { b, one, two, sync, calls, remote } = await setUp();
    const keys = b.key.collection('history');
    const payload = keys.encrypt('theirs', 1, new TextEncoder().encode('9'));
    keys.free();
    await b.client.uploadRecords('history', [{ id: 'theirs', schema: 1, deleted: false, payload, ttl_secs: null }]);
    one.pending = [{ id: 'x', data: 1 }];
    two.pending = [{ id: 'y', data: 2 }];
    for (const r of await sync()) expect(r.status).toBe('fulfilled');
    expect(calls).toContain('pull history');
    expect(calls).not.toContain('pull bookmarks');
    expect(one.received.map((r) => r.id)).toEqual(['theirs']);
    expect(await remote('history')).toEqual(['first', 'theirs', 'x']);
    expect(await remote('bookmarks')).toEqual(['first', 'y']);
  });

  it('a lost answer fails both, and the next sync sorts it out', async () => {
    const { one, two, sync, remote, lose } = await setUp();
    one.pending = [{ id: 'x', data: 1 }];
    two.pending = [{ id: 'y', data: 2 }];
    lose(true);
    for (const r of await sync()) expect(r.status).toBe('rejected');
    lose(false);
    for (const r of await sync()) expect(r.status).toBe('fulfilled');
    expect(await remote('history')).toEqual(['first', 'x']);
    expect(await remote('bookmarks')).toEqual(['first', 'y']);
  });

  it('does not wait for long for one that waits for it', async () => {
    const { a } = await setUp();
    const together = new Together(a.client, 2);
    const upload = { id: 'x', schema: 1, deleted: true, payload: new Uint8Array(), ttl_secs: null };
    expect((await together.uploadRecords('tabs', [upload])).modified).toBeGreaterThan(0);
  });
});
