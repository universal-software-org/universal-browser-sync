import { describe, expect, it } from 'vitest';

import { ApiError, type RecordPage } from '@/api/client';
import { AccountKey } from '@/crypto';
import { type RecordApi, SyncConflictError, SyncEngine } from '@/sync/engine';

import { MemoryCollection, addDevice, memoryCursors, signupDevice } from './helpers';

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
      ['three', true, null],
      ['two', false, { title: 'Two', nested: [1, 2, 3] }],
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

describe('SyncEngine against a misbehaving server', () => {
  const key = () => AccountKey.generate();

  it('aborts when the page cursor does not advance', async () => {
    const stuck: RecordApi = {
      getRecords: async (): Promise<RecordPage> => ({
        records: [],
        last_modified: 5,
        next: { since: 0, after_id: '' },
      }),
      uploadRecords: async () => ({ modified: 1 }),
    };
    await expect(new SyncEngine(stuck, key(), memoryCursors()).sync(new MemoryCollection('tabs'))).rejects.toThrow(
      /did not advance/,
    );
  });

  it('gives up after repeated conflicts', async () => {
    let uploads = 0;
    const alwaysConflict: RecordApi = {
      getRecords: async () => ({ records: [], last_modified: 0, next: null }),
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
        return { records: [], last_modified: 0, next: null };
      },
      uploadRecords: async () => ({ modified: 1 }),
    };
    const engine = new SyncEngine(slow, key(), memoryCursors());
    const c = new MemoryCollection('tabs');
    await Promise.all([engine.sync(c), engine.sync(c), engine.sync(c)]);
    expect(maxActive).toBe(1);
  });
});
