import { describe, expect, it } from 'vitest';

import { ApiError, type RecordPage } from '@/api/client';
import { AccountKey } from '@/crypto';
import { type RecordApi, SyncConflictError, SyncEngine } from '@/sync/engine';

import {
  MemoryCollection,
  addDevice,
  forgettingTombstones,
  memoryCursors,
  restorableServer,
  signupDevice,
} from './helpers';

function engineFor(device: { client: RecordApi; key: AccountKey }, scope: string, options = {}) {
  const cursors = memoryCursors();
  return { engine: new SyncEngine(device.client, device.key, cursors, options, scope), cursors };
}

describe('SyncEngine against the real server', () => {
  it('converges two devices and never re-downloads its own uploads', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ea = engineFor(a, 'a');
    const eb = engineFor(b, 'b');
    const ca = new MemoryCollection('bookmarks');
    const cb = new MemoryCollection('bookmarks');

    ca.pending = [
      { id: 'one', data: { title: 'One', n: 1 } },
      { id: 'two', data: { title: 'Two', nested: [1, 2, 3] } },
      { id: 'three', data: null },
    ];
    expect(await ea.engine.sync(ca)).toMatchObject({ uploaded: 3, downloaded: 0, conflicts: 0 });

    expect(await eb.engine.sync(cb)).toMatchObject({ downloaded: 3, undecryptable: 0 });
    expect(cb.received.map((r) => [r.id, r.deleted, r.data])).toEqual([
      ['one', false, { title: 'One', n: 1 }],
      ['two', false, { title: 'Two', nested: [1, 2, 3] }],
      ['three', true, null],
    ]);

    // 64-bit CBOR timestamps must arrive as numbers: BigInts can't be stored.
    expect(typeof cb.received[0]!.modified).toBe('number');
    expect(typeof eb.cursors.all.get('bookmarks')!.lastModified).toBe('number');

    expect((await eb.engine.sync(cb)).downloaded).toBe(0);
    expect((await ea.engine.sync(ca)).downloaded).toBe(0);
  });

  it('stores payloads at bucket sizes, so lengths say little about the content', async () => {
    const a = await signupDevice();
    const { engine } = engineFor(a, 'a');
    const c = new MemoryCollection('history');
    c.pending = [
      { id: 'short', data: { url: 'https://a.example/' } },
      { id: 'longer', data: { url: 'https://a.example/' + 'x'.repeat(150) } },
    ];
    await engine.sync(c);
    const page = await a.client.getRecords('history', { since: 0, limit: 10 });
    const sizes = page.records.map((r) => r.payload.length);
    // version byte + nonce + tag around a plaintext padded to a multiple of 256
    expect(sizes).toEqual([1 + 24 + 256 + 16, 1 + 24 + 256 + 16]);
  });

  it('pulls and retries when another device writes between pull and push', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ea = engineFor(a, 'a');
    const eb = engineFor(b, 'b');
    const ca = new MemoryCollection('history');
    const cb = new MemoryCollection('history');
    await eb.engine.sync(cb);

    ca.pending = [{ id: 'from-a', data: 'a' }];
    cb.pending = [{ id: 'from-b', data: 'b' }];
    let injected = false;
    cb.beforeCollect = async () => {
      if (injected) return;
      injected = true;
      await ea.engine.sync(ca); // lands after B's pull, before B's upload
    };

    const result = await eb.engine.sync(cb);
    expect(result.conflicts).toBe(1);
    expect(result.uploaded).toBe(1);
    expect(cb.received.map((r) => r.id)).toEqual(['from-a']);
    expect((await ea.engine.sync(ca)).downloaded).toBe(1);
    expect(ca.received.map((r) => r.id)).toEqual(['from-b']);
  });

  it('uploads in batches and pulls across pages', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ca = new MemoryCollection('history');
    ca.pending = Array.from({ length: 1203 }, (_, i) => ({ id: `r${i}`, data: { i } }));
    expect((await engineFor(a, 'a', { batchSize: 500 }).engine.sync(ca)).uploaded).toBe(1203);

    const cb = new MemoryCollection('history');
    expect((await engineFor(b, 'b', { pageSize: 250 }).engine.sync(cb)).downloaded).toBe(1203);
    expect(new Set(cb.received.map((r) => r.id)).size).toBe(1203);
  });

  it('skips records it cannot decrypt instead of wedging the collection', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    // A record encrypted under a different key, as a corrupt or foreign client would write.
    const wrongKeys = AccountKey.generate().collection('tabs');
    await a.client.uploadRecords('tabs', [
      {
        id: 'bad',
        schema: 1,
        deleted: false,
        payload: wrongKeys.encrypt('bad', 1, new Uint8Array([1])),
        ttl_secs: null,
      },
    ]);
    const ca = new MemoryCollection('tabs');
    ca.pending = [{ id: 'good', data: 'ok' }];
    await engineFor(a, 'a').engine.sync(ca);

    const cb = new MemoryCollection('tabs');
    const { engine, cursors } = engineFor(b, 'b');
    expect(await engine.sync(cb)).toMatchObject({ downloaded: 1, undecryptable: 1 });
    expect(cb.received.map((r) => r.id)).toEqual(['good']);
    expect(cursors.all.get('tabs')?.since).toBeGreaterThan(0);
  });
});

/** Counts the engine's requests, passing them on to the real client. */
function counting(api: RecordApi) {
  const calls = { pulls: 0, uploads: 0 };
  const wrapped: RecordApi = {
    getRecords: (c, q) => {
      calls.pulls += 1;
      return api.getRecords(c, q);
    },
    uploadRecords: (c, r, since) => {
      calls.uploads += 1;
      return api.uploadRecords(c, r, since);
    },
  };
  return { calls, wrapped };
}

describe('SyncEngine uploading first after a local change', () => {
  it('uploads without pulling when nothing else was written', async () => {
    const a = await signupDevice();
    const { calls, wrapped } = counting(a.client);
    const cursors = memoryCursors();
    const engine = new SyncEngine(wrapped, a.key, cursors, {}, 'first');
    const c = new MemoryCollection('tabs');
    await engine.sync(c); // a complete pull
    calls.pulls = 0;

    c.pending = [{ id: 'mine', data: 1 }];
    expect(await engine.sync(c, { uploadFirst: true })).toMatchObject({ uploaded: 1, conflicts: 0 });
    expect(calls).toEqual({ pulls: 0, uploads: 1 });
    // The cursor moved past our upload, so a later pull doesn't fetch it again.
    expect((await engine.sync(c)).downloaded).toBe(0);
  });

  it('makes no request when there is nothing to upload', async () => {
    const a = await signupDevice();
    const { calls, wrapped } = counting(a.client);
    const engine = new SyncEngine(wrapped, a.key, memoryCursors(), {}, 'idle');
    const c = new MemoryCollection('tabs');
    await engine.sync(c);
    calls.pulls = 0;
    await engine.sync(c, { uploadFirst: true });
    expect(calls).toEqual({ pulls: 0, uploads: 0 });
  });

  it('pulls and retries when another device wrote since its last pull', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ea = engineFor(a, 'a');
    const eb = engineFor(b, 'b');
    const ca = new MemoryCollection('history');
    const cb = new MemoryCollection('history');
    await eb.engine.sync(cb);
    ca.pending = [{ id: 'from-a', data: 'a' }];
    await ea.engine.sync(ca);

    cb.pending = [{ id: 'from-b', data: 'b' }];
    const result = await eb.engine.sync(cb, { uploadFirst: true });
    expect(result).toMatchObject({ conflicts: 1, uploaded: 1, downloaded: 1 });
    expect(cb.received.map((r) => r.id)).toEqual(['from-a']);
    expect((await ea.engine.sync(ca)).downloaded).toBe(1);
    expect(ca.received.map((r) => r.id)).toEqual(['from-b']);
  });

  it('pulls first when its last pull did not reach the end', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ca = new MemoryCollection('history');
    ca.pending = Array.from({ length: 30 }, (_, i) => ({ id: `r${i}`, data: i }));
    await engineFor(a, 'a').engine.sync(ca);

    // B stops after one page, as if interrupted: its cursor is mid-collection.
    const { calls, wrapped } = counting(b.client);
    const cursors = memoryCursors();
    const page = await b.client.getRecords('history', { since: 0, limit: 10 });
    const last = page.records.at(-1)!;
    await cursors.set('history', {
      since: last.modified,
      afterId: last.id,
      lastModified: page.last_modified,
      complete: false,
    });
    const cb = new MemoryCollection('history');
    cb.pending = [{ id: 'from-b', data: 'b' }];
    // An upload first would succeed (nothing changed) and skip the 20 unread records.
    const result = await new SyncEngine(wrapped, b.key, cursors, { pageSize: 10 }, 'b').sync(cb, {
      uploadFirst: true,
    });
    expect(result).toMatchObject({ downloaded: 20, uploaded: 1, conflicts: 0 });
    expect(calls.pulls).toBeGreaterThan(0);
  });

  it('re-reads from the start when the server forgot tombstones it never read', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ea = engineFor(a, 'a');
    const server = forgettingTombstones(b.client);
    const eb = new SyncEngine(server.api, b.key, memoryCursors(), { pageSize: 2 }, 'b');
    const ca = new MemoryCollection('bookmarks');
    const cb = new MemoryCollection('bookmarks');

    ca.pending = ['x', 'y', 'z'].map((id) => ({ id, data: id }));
    await ea.engine.sync(ca);
    await eb.sync(cb);
    // The first pull starts from the beginning, so it reconciles too.
    expect(cb.reconciled).toEqual([['x', 'y', 'z']]);

    // While B is away, A deletes y and adds w, and the server purges y's tombstone.
    ca.pending = [
      { id: 'y', data: null },
      { id: 'w', data: 'w' },
    ];
    await ea.engine.sync(ca);
    server.forget();

    cb.received = [];
    expect(await eb.sync(cb)).toMatchObject({ downloaded: 3 });
    expect(cb.received.map((r) => r.id).sort()).toEqual(['w', 'x', 'z']);
    expect(cb.reconciled.at(-1)).toEqual(['w', 'x', 'z']);

    // Caught up now: the next sync is incremental again.
    expect(await eb.sync(cb)).toMatchObject({ downloaded: 0 });
    expect(cb.reconciled).toHaveLength(2);
  });

  it('uploads everything again when the server was restored from before what it read', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const server = restorableServer(a.client);
    const cursors = memoryCursors();
    const ea = new SyncEngine(server.api, a.key, cursors, {}, 'a');
    const ca = new MemoryCollection('bookmarks');

    ca.pending = [
      { id: 'x', data: 'x' },
      { id: 'y', data: 'y' },
    ];
    await ea.sync(ca);
    const backup = cursors.all.get('bookmarks')!.lastModified;
    ca.pending = [{ id: 'z', data: 'z' }];
    await ea.sync(ca);
    const epoch = cursors.all.get('bookmarks')!.epoch;

    // The server is restored from a backup taken before z, and B writes w.
    server.restore(backup, cursors.all.get('bookmarks')!.lastModified);
    const cb = new MemoryCollection('bookmarks');
    cb.pending = [{ id: 'w', data: 'w' }];
    await engineFor(b, 'b').engine.sync(cb);

    // A local change uploads first; B's write makes that a 412, and the pull
    // that follows finds the new epoch.
    ca.onForget = () => (ca.pending = ['x', 'y', 'z', 'n'].map((id) => ({ id, data: id })));
    ca.pending = [{ id: 'n', data: 'n' }];
    ca.received = [];
    const result = await ea.sync(ca, { uploadFirst: true });
    expect(ca.forgets).toBe(1);
    expect(result).toMatchObject({ uploaded: 4, conflicts: 1 });
    expect(ca.received.map((r) => r.id).sort()).toEqual(['w', 'x', 'y']);
    expect(cursors.all.get('bookmarks')!.epoch).not.toBe(epoch);

    // Recovered: the next sync is incremental again.
    expect(await ea.sync(ca)).toMatchObject({ downloaded: 0, uploaded: 0 });
    expect(ca.forgets).toBe(1);
  });

  it('carries on when the server was restored from after what it read', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const ea = engineFor(a, 'a');
    const server = restorableServer(b.client);
    const cursors = memoryCursors();
    const eb = new SyncEngine(server.api, b.key, cursors, {}, 'b');
    const ca = new MemoryCollection('bookmarks');
    const cb = new MemoryCollection('bookmarks');

    ca.pending = [{ id: 'x', data: 'x' }];
    await ea.engine.sync(ca);
    await eb.sync(cb);
    // A writes again and the backup is taken; nothing B read is lost.
    ca.pending = [{ id: 'y', data: 'y' }];
    await ea.engine.sync(ca);
    const backup = ea.cursors.all.get('bookmarks')!.lastModified;
    server.restore(backup, backup);

    cb.received = [];
    expect(await eb.sync(cb)).toMatchObject({ downloaded: 1 });
    expect(cb.received.map((r) => r.id)).toEqual(['y']);
    expect(cb.forgets).toBe(0);
    expect(cb.reconciled).toHaveLength(1);
  });

  it('starts an unfinished pull over after a restore, which can bring back a record behind it', async () => {
    const a = await signupDevice();
    const tombstone = (id: string, modified: number) => ({
      id,
      modified,
      schema: 1,
      deleted: true,
      payload: new Uint8Array(),
    });
    // r0 was written again after the backup, so it comes after r1 until the restore puts the
    // older r0 back before it. Nothing this device had read is lost.
    let restored = false;
    const server: RecordApi = {
      getRecords: async (_, { since = 0 }) => {
        const all = restored ? [tombstone('r0', 10), tombstone('r1', 20)] : [tombstone('r1', 20), tombstone('r0', 30)];
        const [first, ...rest] = all.filter((r) => r.modified > since);
        const page: RecordPage = {
          records: first ? [first] : [],
          last_modified: all.at(-1)!.modified,
          tombstones_purged_until: 0,
          epoch: restored ? 'after' : 'before',
          restored_until: restored ? 20 : 0,
          next: rest.length > 0 ? { since: first!.modified, after_id: first!.id } : null,
        };
        restored = true;
        return page;
      },
      uploadRecords: async () => ({ modified: 40 }),
    };
    const c = new MemoryCollection('bookmarks');
    await new SyncEngine(server, a.key, memoryCursors(), {}, 'unfinished').sync(c);
    expect(c.received.map((r) => r.id)).toContain('r0');
    expect(c.forgets).toBe(0);
  });

  it('forgets the tombstones it read when a purge makes it start over, so a purged one is not taken as deleted', async () => {
    const a = await signupDevice();
    const tombstone = { id: 'r0', modified: 10, schema: 1, deleted: true, payload: new Uint8Array() };
    const page = (p: Partial<RecordPage>): RecordPage => ({
      records: [],
      last_modified: 40,
      tombstones_purged_until: 0,
      epoch: 'e',
      restored_until: 0,
      next: null,
      ...p,
    });
    // Between the first page and the second, the server purges old tombstones, r0's among them.
    const server: RecordApi = {
      getRecords: async (_, { since = 0, after_id }) => {
        if (since === 5) return page({ records: [tombstone], next: { since: 10, after_id: 'r0' } });
        if (after_id === 'r0') return page({ tombstones_purged_until: 12 });
        return page({ tombstones_purged_until: 12 });
      },
      uploadRecords: async () => ({ modified: 40 }),
    };
    const cursors = memoryCursors();
    await cursors.set('bookmarks', { since: 5, lastModified: 5, complete: true, epoch: 'e' });
    const c = new MemoryCollection('bookmarks');
    await new SyncEngine(server, a.key, cursors, {}, 'purged').sync(c);
    // The full read that follows lists no r0 at all: the device must treat it as missing, not as
    // a deletion it already handled (that deletion was staged on the read that was thrown away).
    expect(c.reconciled).toEqual([[]]);
    expect(c.reconciledDeleted).toEqual([[]]);
  });

  it('starts an interrupted re-read over, so no live ID is missed', async () => {
    const a = await signupDevice();
    const ca = new MemoryCollection('bookmarks');
    ca.pending = Array.from({ length: 5 }, (_, i) => ({ id: `r${i}`, data: i }));
    await engineFor(a, 'a').engine.sync(ca);

    let pulls = 0;
    const flaky: RecordApi = {
      getRecords: async (c, q) => {
        if (++pulls === 2) throw new Error('offline');
        return a.client.getRecords(c, q);
      },
      uploadRecords: (c, r, since) => a.client.uploadRecords(c, r, since),
    };
    const cursors = memoryCursors();
    const c = new MemoryCollection('bookmarks');
    await expect(new SyncEngine(flaky, a.key, cursors, { pageSize: 2 }, 'flaky').sync(c)).rejects.toThrow('offline');
    expect(cursors.all.get('bookmarks')).toMatchObject({ full: true, complete: false });

    await new SyncEngine(flaky, a.key, cursors, { pageSize: 2 }, 'flaky').sync(c);
    expect(c.reconciled).toEqual([['r0', 'r1', 'r2', 'r3', 'r4']]);
    expect(cursors.all.get('bookmarks')).not.toHaveProperty('full');
  });
});

describe('SyncEngine against a misbehaving server', () => {
  const key = () => AccountKey.generate();

  it('aborts when the page cursor does not advance', async () => {
    const stuck: RecordApi = {
      getRecords: async (): Promise<RecordPage> => ({
        records: [],
        last_modified: 5,
        tombstones_purged_until: 0,
        epoch: 'e',
        restored_until: 0,
        next: { since: 0, after_id: '' },
      }),
      uploadRecords: async () => ({ modified: 1 }),
    };
    await expect(new SyncEngine(stuck, key(), memoryCursors()).sync(new MemoryCollection('tabs'))).rejects.toThrow(
      /did not advance/,
    );
  });

  it('aborts when a page holds more records than asked for', async () => {
    const flooding: RecordApi = {
      getRecords: async (_, query): Promise<RecordPage> => ({
        records: Array.from({ length: query.limit! + 1 }, (_, i) => ({
          id: `r${i}`,
          modified: 1,
          schema: 1,
          deleted: true,
          payload: new Uint8Array(),
        })),
        last_modified: 1,
        tombstones_purged_until: 0,
        epoch: 'e',
        restored_until: 0,
        next: null,
      }),
      uploadRecords: async () => ({ modified: 1 }),
    };
    const engine = new SyncEngine(flooding, key(), memoryCursors(), { pageSize: 10 });
    await expect(engine.sync(new MemoryCollection('tabs'))).rejects.toThrow(/more records than asked for/);
  });

  it('gives up on a feed that never ends', async () => {
    let since = 0;
    const endless: RecordApi = {
      getRecords: async (): Promise<RecordPage> => {
        since += 1;
        return {
          records: [],
          last_modified: since,
          tombstones_purged_until: 0,
          epoch: 'e',
          restored_until: 0,
          next: { since, after_id: '' },
        };
      },
      uploadRecords: async () => ({ modified: 1 }),
    };
    const engine = new SyncEngine(endless, key(), memoryCursors(), { maxPages: 50 });
    await expect(engine.sync(new MemoryCollection('tabs'))).rejects.toThrow(/more than 50 pages/);
    expect(since).toBe(50);
  });

  it('gives up when the epoch keeps changing', async () => {
    let pulls = 0;
    const c = new MemoryCollection('tabs');
    let forgotten = 0;
    c.forgetRemote = async () => {
      forgotten += 1;
    };
    const flipping: RecordApi = {
      getRecords: async (): Promise<RecordPage> => {
        pulls += 1;
        return {
          records: [],
          last_modified: 10,
          tombstones_purged_until: 0,
          epoch: pulls % 2 ? 'a' : 'b',
          restored_until: 0,
          next: null,
        };
      },
      uploadRecords: async () => ({ modified: 1 }),
    };
    const cursors = memoryCursors();
    await cursors.set('tabs', { since: 5, lastModified: 5, complete: true, epoch: 'b' });
    await expect(new SyncEngine(flipping, key(), cursors).sync(c)).rejects.toThrow(/restarted the pull too often/);
    expect(pulls).toBe(4);
    expect(forgotten).toBeLessThanOrEqual(3);
  });

  it('gives up after repeated conflicts', async () => {
    let uploads = 0;
    const alwaysConflict: RecordApi = {
      getRecords: async () => ({
        records: [],
        last_modified: 0,
        tombstones_purged_until: 0,
        epoch: 'e',
        restored_until: 0,
        next: null,
      }),
      uploadRecords: async () => {
        uploads += 1;
        throw new ApiError(412, 'modified_since', 'conflict');
      },
    };
    const c = new MemoryCollection('tabs');
    c.pending = [{ id: 'x', data: 1 }];
    const engine = new SyncEngine(alwaysConflict, key(), memoryCursors(), { maxConflictRetries: 3 });
    await expect(engine.sync(c)).rejects.toBeInstanceOf(SyncConflictError);
    expect(uploads).toBe(4);
  });

  it('serializes concurrent syncs of the same collection', async () => {
    let active = 0;
    let maxActive = 0;
    const slow: RecordApi = {
      getRecords: async () => {
        active += 1;
        maxActive = Math.max(maxActive, active);
        await new Promise((r) => setTimeout(r, 20));
        active -= 1;
        return { records: [], last_modified: 0, tombstones_purged_until: 0, epoch: 'e', restored_until: 0, next: null };
      },
      uploadRecords: async () => ({ modified: 1 }),
    };
    const engine = new SyncEngine(slow, key(), memoryCursors());
    const c = new MemoryCollection('tabs');
    await Promise.all([engine.sync(c), engine.sync(c), engine.sync(c)]);
    expect(maxActive).toBe(1);
  });
});
