import { describe, expect, it } from 'vitest';

import {
  type Collection,
  type Cursor,
  SyncEngine,
  forgetStoredCursor,
  storageCursorStore,
  whileNotSyncing,
} from '@/sync/engine';

import { signupDevice } from './helpers';

/** A storage item whose reads and writes yield, as the real one does. */
function slowItem(initial: Record<string, Cursor>) {
  let value = initial;
  const tick = () => new Promise<void>((r) => setTimeout(r, 5));
  return {
    get value() {
      return value;
    },
    async getValue() {
      const v = value;
      await tick();
      return v;
    },
    async setValue(v: Record<string, Cursor>) {
      await tick();
      value = v;
    },
  };
}

const cursor = (since: number): Cursor => ({ since, lastModified: since, complete: true });

describe('cursor storage shared by all collections', () => {
  it('keeps every update when collections save and forget at the same time', async () => {
    const item = slowItem({ tabs: cursor(1), history: cursor(1), bookmarks: cursor(1) });
    const store = storageCursorStore(item);
    await Promise.all([
      store.set('tabs', cursor(2)),
      forgetStoredCursor(item, 'history'),
      store.set('bookmarks', cursor(3)),
    ]);
    expect(item.value).toEqual({ tabs: cursor(2), bookmarks: cursor(3) });
  });
});

describe('a sync and a forget of the same collection', () => {
  const empty: Collection = {
    name: 'bookmarks',
    schema: 1,
    applyIncoming: async () => undefined,
    collectOutgoing: async () => [],
    onUploaded: async () => undefined,
  };

  it('forgetting waits for a sync in progress', async () => {
    const a = await signupDevice();
    const log: string[] = [];
    let release!: () => void;
    const held = new Promise<void>((r) => (release = r));
    const slow: Collection = {
      ...empty,
      collectOutgoing: async () => {
        log.push('sync running');
        await held;
        log.push('sync done');
        return [];
      },
    };
    const engine = new SyncEngine(a.client, a.key, { get: async () => undefined, set: async () => undefined });
    const sync = engine.sync(slow);
    await new Promise((r) => setTimeout(r, 200));
    const forget = whileNotSyncing('bookmarks', async () => void log.push('forgotten'));
    await new Promise((r) => setTimeout(r, 50));
    expect(log).toEqual(['sync running']);
    release();
    await Promise.all([sync, forget]);
    expect(log).toEqual(['sync running', 'sync done', 'forgotten']);
  });

  it('skips a sync whose collection was switched off while it waited', async () => {
    const a = await signupDevice();
    let touched = false;
    const engine = new SyncEngine(a.client, a.key, { get: async () => undefined, set: async () => undefined }, {});
    const result = await engine.sync(
      { ...empty, collectOutgoing: async () => ((touched = true), []) },
      { stillWanted: async () => false },
    );
    expect(touched).toBe(false);
    expect(result).toEqual({ downloaded: 0, uploaded: 0, undecryptable: 0, conflicts: 0 });
  });
});
