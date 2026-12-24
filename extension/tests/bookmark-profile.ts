// A browser profile for bookmark tests: fake browser bookmarks, the real sync engine and bookmark
// store, and a way to stop the extension partway through a sync.
import { BookmarksCollection, type Flavor } from '@/collections/bookmarks';
import { LOCAL_BOOKMARKS, createBookmarkStore } from '@/lib/bookmark-store';
import { type RecordApi, SyncEngine } from '@/sync/engine';

import { FakeBookmarks } from './fake-bookmarks';
import { type TestDevice, memoryCursors } from './helpers';

export function browserProfile(
  device: TestDevice,
  flavor: Flavor,
  name: string,
  api: RecordApi = device.client,
  batchSize?: number,
) {
  const bookmarks = new FakeBookmarks(flavor);
  const fresh = () => {
    const dbName = `test-${name}-${crypto.randomUUID()}`;
    const cursors = memoryCursors();
    const engine = new SyncEngine(api, device.key, cursors, { batchSize }, name);
    const real = createBookmarkStore(device.key.collection(LOCAL_BOOKMARKS), dbName);
    const alive = () => {
      if (budget < 0) throw new Error('the browser stopped the extension');
    };
    const store: typeof real = {
      ...real,
      async putMirror(guid, entry) {
        budget -= 1;
        alive();
        await real.putMirror(guid, entry);
      },
      async added(guid, nativeId, entry) {
        // One transaction. The browser added the bookmark just before, and stops after or, `losesAdded`, before it.
        budget -= 1;
        if (losesAdded) alive();
        await real.added(guid, nativeId, entry);
        alive();
      },
      async putMirrors(entries) {
        budget -= 1;
        alive();
        await real.putMirrors(entries);
      },
      async uploaded(records) {
        // One transaction: stopped partway through it, none of it is written.
        const all = [...records];
        budget -= all.filter(([, record]) => record).length;
        alive();
        await real.uploaded(all);
      },
      async clearStaged() {
        alive();
        await real.clearStaged();
      },
    };
    const collection = new BookmarksCollection({ api: bookmarks, store, flavor });
    return { dbName, cursors, sync: () => engine.sync(collection) };
  };
  let budget = Number.POSITIVE_INFINITY;
  let losesAdded = false;
  let state = fresh();
  return {
    bookmarks,
    /** Stops the extension after so many writes; `unnoted`: even a bookmark it just added is not written down. */
    stopAfter: (changes: number, { unnoted = false } = {}) => {
      losesAdded = unnoted;
      budget = changes;
    },
    get dbName() {
      return state.dbName;
    },
    sync: () => state.sync(),
    /** Forgets how far this device has read, so its next pull starts from the beginning. */
    rereadAll: () => state.cursors.all.clear(),
    readUpTo: () => state.cursors.all.get('bookmarks')?.lastModified ?? 0,
    /** Drops all sync state but keeps the browser's bookmarks, as switching bookmark sync off does. */
    forget: () => {
      state = fresh();
    },
  };
}

export type Profile = ReturnType<typeof browserProfile>;
