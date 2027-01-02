// IndexedDB for per-record state that is too large for storage.local (which reads and writes whole
// values at once): the schema, opening, and clearing. The history queue and mirror are in
// `history-store.ts`, the bookmark state in `bookmark-store.ts`.
//
// Nothing here names a page or a bookmark in plaintext. Bookmark state is sealed under a key
// derived from the account key, since it is only touched while syncing. The history queue is
// written on every visit, locked or not, so its entries are sealed to a public key (see
// `history-queue-key.ts`). The history mirror and the list of synthetic visits are keyed by record
// ID, an HMAC of the URL, and hold only visit times. Unfinished history writes name their page, so
// they are sealed like the queue.
import { type DBSchema, type IDBPDatabase, openDB } from 'idb';

import type { SealedEntry } from './history-queue-key';

export interface UbsDb extends DBSchema {
  /** Last known remote visit times per history record ID (descending, ms). */
  historyMirror: { key: string; value: number[] };
  /** Local history changes awaiting upload, sealed, keyed by an increasing number. A URL marked
   *  again gets another entry; reads merge them. */
  historyDirty: { key: number; value: SealedEntry };
  /** Visit times (ms) that exist locally only because sync added them at sync
   *  time (Chrome cannot backdate visits); never uploaded. Keyed by record ID. */
  historySynthetic: { key: string; value: number[] };
  /** When each page was last deleted (ms), as its record says; carried into later uploads. */
  historyDeleted: { key: string; value: number };
  /** Changes to the browser's history that sync has begun and not finished, and visits Chrome can't
   *  hold that are still to be uploaded (a sealed `UnfinishedHistory`). Keyed by record ID. */
  historyUnfinished: { key: string; value: SealedEntry };
  /** Sync GUID -> this browser's bookmark ID. */
  bookmarkMap: { key: string; value: string };
  /** GUIDs given to local items whose first upload has not succeeded; value unused. */
  bookmarkProvisional: { key: string; value: true };
  /** Sync GUID -> last known remote record (a sealed `BookmarkMirrorEntry`). */
  bookmarkMirror: { key: string; value: Uint8Array };
  /** Records pulled but not yet applied to the local tree (sealed; `null` = deleted). */
  bookmarkStaged: { key: string; value: Uint8Array };
}

const STORES = [
  'historyMirror',
  'historyDirty',
  'historySynthetic',
  'historyUnfinished',
  'historyDeleted',
  'bookmarkMap',
  'bookmarkProvisional',
  'bookmarkMirror',
  'bookmarkStaged',
] as const satisfies readonly (keyof UbsDb)[];

export const DEFAULT_NAME = 'ubs';
/** Databases older than this hold data in shapes no longer read. */
const OLDEST_KEPT = 5;
const open = new Map<string, Promise<IDBPDatabase<UbsDb>>>();

export function openUbsDb(name = DEFAULT_NAME): Promise<IDBPDatabase<UbsDb>> {
  let db = open.get(name);
  if (db) return db;
  // Pre-release, so there are no migrations: a change to what a store holds starts over from an
  // empty database (raise `OLDEST_KEPT`). A new store is simply added. The version only goes up.
  db = openDB<UbsDb>(name, 7, {
    upgrade(database, oldVersion) {
      if (oldVersion < OLDEST_KEPT) {
        for (const store of Array.from(database.objectStoreNames)) database.deleteObjectStore(store);
      }
      for (const store of STORES) {
        if (!database.objectStoreNames.contains(store)) database.createObjectStore(store);
      }
    },
  });
  open.set(name, db);
  return db;
}

/** Empties every store; used on sign-out. */
export async function clearUbsDb(): Promise<void> {
  const database = await openUbsDb();
  const names = [...database.objectStoreNames];
  const tx = database.transaction(names, 'readwrite');
  await Promise.all(names.map((name) => tx.objectStore(name).clear()));
  await tx.done;
}
