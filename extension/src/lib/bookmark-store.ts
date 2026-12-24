// The bookmark sync state in IndexedDB, sealed under a key derived from the account key (see `db.ts`).
import type { BookmarkRecord } from '@/collections/bookmarks';
import type { CollectionKeys } from '@/crypto';

import { decodeJson, encodeJson } from './bytes';
import { DEFAULT_NAME, type UbsDb, openUbsDb } from './db';
import type { IDBPDatabase } from 'idb';

export interface BookmarkMirrorEntry {
  record: BookmarkRecord;
  /** This browser cannot hold the item (e.g. separators in Chrome). */
  unrepresentable?: boolean;
}

/** Bookmark persistence used by the bookmarks collection; swappable in tests. Each call is one
 *  transaction, which costs about as much as hundreds of writes in it: what changes many items
 *  takes them all at once. */
export interface BookmarkStore {
  stage(records: Iterable<[guid: string, record: BookmarkRecord | null]>): Promise<void>;
  allStaged(): Promise<Map<string, BookmarkRecord | null>>;
  clearStaged(): Promise<void>;
  allMirror(): Promise<Map<string, BookmarkMirrorEntry>>;
  putMirror(guid: string, entry: BookmarkMirrorEntry): Promise<void>;
  putMirrors(entries: Iterable<[guid: string, entry: BookmarkMirrorEntry]>): Promise<void>;
  deleteMirrors(guids: Iterable<string>): Promise<void>;
  clearMirror(): Promise<void>;
  allMap(): Promise<Map<string, string>>;
  setMap(guid: string, nativeId: string): Promise<void>;
  /** An item added here for a record: its GUID and mirror at once. With only the first written, a
   *  deletion made here before the next sync would pass for an addition that never finished. */
  added(guid: string, nativeId: string, entry: BookmarkMirrorEntry): Promise<void>;
  deleteMap(guid: string): Promise<void>;
  /** Maps local items to GUIDs new with them, provisional until their upload succeeds. */
  addProvisional(items: Iterable<[guid: string, nativeId: string]>): Promise<void>;
  /** The server took these records (`null`: a deletion): mirrors them, and settles their GUIDs. */
  uploaded(records: Iterable<[guid: string, record: BookmarkRecord | null]>): Promise<void>;
  /** Deleted for good: forgets the item's mirror and its GUID. */
  forget(guid: string): Promise<void>;
  /** GUIDs given to items not yet uploaded: they may still be adopted into a remote record. */
  provisional(): Promise<Set<string>>;
  /** Whether a first sync was started and has not finished, so a resumed one behaves like it. */
  firstSync(): Promise<boolean>;
  /** Turning it off also forgets the folders noted with `markEmptied`. */
  setFirstSync(on: boolean): Promise<void>;
  /** Native IDs of folders the first sync moved bookmarks out of. */
  emptied(): Promise<string[]>;
  markEmptied(nativeId: string): Promise<void>;
}

/** Forgets all bookmark sync state, for when bookmark sync is switched off. */
export async function clearBookmarkState(dbName = DEFAULT_NAME): Promise<void> {
  const tx = (await openUbsDb(dbName)).transaction(
    ['bookmarkMap', 'bookmarkProvisional', 'bookmarkMirror', 'bookmarkStaged'],
    'readwrite',
  );
  await Promise.all([
    tx.objectStore('bookmarkMap').clear(),
    tx.objectStore('bookmarkProvisional').clear(),
    tx.objectStore('bookmarkMirror').clear(),
    tx.objectStore('bookmarkStaged').clear(),
    tx.done,
  ]);
}

/** Seals local values like records; the ID binds each to its store and GUID. */
export type LocalKeys = Pick<CollectionKeys, 'encrypt' | 'decrypt'>;
/** The account key's collection for this device's own bookmark state; never uploaded. */
export const LOCAL_BOOKMARKS = 'local/bookmarks';
const LOCAL_SCHEMA = 1;
// Kept beside the provisional GUIDs; `#` never starts a GUID.
const FIRST_SYNC = '#first-sync';
const EMPTIED = '#emptied:';

async function allEntries<K extends 'bookmarkMap' | 'bookmarkMirror' | 'bookmarkStaged'>(
  db: IDBPDatabase<UbsDb>,
  store: K,
): Promise<Map<string, UbsDb[K]['value']>> {
  const tx = db.transaction(store);
  const [keys, values] = await Promise.all([tx.store.getAllKeys(), tx.store.getAll()]);
  return new Map(keys.map((k, i) => [k as string, values[i]!]));
}

/** Opens every sealed value; one that can't be opened counts as absent. */
function openAll<T>(keys: LocalKeys, prefix: string, sealed: Map<string, Uint8Array>): Map<string, T> {
  const out = new Map<string, T>();
  for (const [guid, bytes] of sealed) {
    try {
      out.set(guid, decodeJson<T>(keys.decrypt(`${prefix}:${guid}`, LOCAL_SCHEMA, bytes)));
    } catch {
      // Sealed under another account's key; the next sync treats it as unknown.
    }
  }
  return out;
}

/** A bookmark store in the named database, sealing state with `keys` (from `LOCAL_BOOKMARKS`). */
export function createBookmarkStore(keys: LocalKeys, dbName = DEFAULT_NAME): BookmarkStore {
  const db = () => openUbsDb(dbName);
  const seal = (prefix: string, guid: string, value: unknown) =>
    keys.encrypt(`${prefix}:${guid}`, LOCAL_SCHEMA, encodeJson(value));
  const uploaded: BookmarkStore['uploaded'] = async (records) => {
    const sealed = [...records].map(([guid, record]) => [guid, record && seal('mirror', guid, { record })] as const);
    const tx = (await db()).transaction(['bookmarkMirror', 'bookmarkMap', 'bookmarkProvisional'], 'readwrite');
    const mirror = tx.objectStore('bookmarkMirror');
    await Promise.all([
      ...sealed.flatMap(
        ([guid, value]): Array<Promise<unknown>> => [
          tx.objectStore('bookmarkProvisional').delete(guid),
          ...(value ? [mirror.put(value, guid)] : [mirror.delete(guid), tx.objectStore('bookmarkMap').delete(guid)]),
        ],
      ),
      tx.done,
    ]);
  };
  return {
    async stage(records) {
      const sealed = [...records].map(([guid, record]) => [guid, seal('staged', guid, record)] as const);
      const tx = (await db()).transaction('bookmarkStaged', 'readwrite');
      await Promise.all([...sealed.map(([guid, value]) => tx.store.put(value, guid)), tx.done]);
    },
    async allStaged() {
      return openAll<BookmarkRecord | null>(keys, 'staged', await allEntries(await db(), 'bookmarkStaged'));
    },
    async clearStaged() {
      await (await db()).clear('bookmarkStaged');
    },
    async allMirror() {
      return openAll<BookmarkMirrorEntry>(keys, 'mirror', await allEntries(await db(), 'bookmarkMirror'));
    },
    async putMirror(guid, entry) {
      await (await db()).put('bookmarkMirror', seal('mirror', guid, entry), guid);
    },
    async putMirrors(entries) {
      const sealed = [...entries].map(([guid, entry]) => [guid, seal('mirror', guid, entry)] as const);
      const tx = (await db()).transaction('bookmarkMirror', 'readwrite');
      await Promise.all([...sealed.map(([guid, value]) => tx.store.put(value, guid)), tx.done]);
    },
    async deleteMirrors(guids) {
      const tx = (await db()).transaction('bookmarkMirror', 'readwrite');
      await Promise.all([...[...guids].map((guid) => tx.store.delete(guid)), tx.done]);
    },
    async clearMirror() {
      await (await db()).clear('bookmarkMirror');
    },
    async allMap() {
      return allEntries(await db(), 'bookmarkMap');
    },
    async setMap(guid, nativeId) {
      await (await db()).put('bookmarkMap', nativeId, guid);
    },
    async added(guid, nativeId, entry) {
      const sealed = seal('mirror', guid, entry);
      const tx = (await db()).transaction(['bookmarkMap', 'bookmarkMirror'], 'readwrite');
      await Promise.all([
        tx.objectStore('bookmarkMap').put(nativeId, guid),
        tx.objectStore('bookmarkMirror').put(sealed, guid),
        tx.done,
      ]);
    },
    async deleteMap(guid) {
      const tx = (await db()).transaction(['bookmarkMap', 'bookmarkProvisional'], 'readwrite');
      await Promise.all([
        tx.objectStore('bookmarkMap').delete(guid),
        tx.objectStore('bookmarkProvisional').delete(guid),
        tx.done,
      ]);
    },
    async addProvisional(items) {
      const tx = (await db()).transaction(['bookmarkMap', 'bookmarkProvisional'], 'readwrite');
      const map = tx.objectStore('bookmarkMap');
      const provisional = tx.objectStore('bookmarkProvisional');
      await Promise.all([
        ...[...items].flatMap(([guid, nativeId]) => [map.put(nativeId, guid), provisional.put(true, guid)]),
        tx.done,
      ]);
    },
    uploaded,
    forget: (guid) => uploaded([[guid, null]]),
    async provisional() {
      const keys = (await (await db()).getAllKeys('bookmarkProvisional')) as string[];
      return new Set(keys.filter((k) => !k.startsWith('#')));
    },
    async firstSync() {
      return (await (await db()).get('bookmarkProvisional', FIRST_SYNC)) !== undefined;
    },
    async setFirstSync(on) {
      if (on) {
        await (await db()).put('bookmarkProvisional', true, FIRST_SYNC);
        return;
      }
      for (const key of (await (await db()).getAllKeys('bookmarkProvisional')) as string[]) {
        if (key.startsWith('#')) await (await db()).delete('bookmarkProvisional', key);
      }
    },
    async emptied() {
      const keys = (await (await db()).getAllKeys('bookmarkProvisional')) as string[];
      return keys.filter((k) => k.startsWith(EMPTIED)).map((k) => k.slice(EMPTIED.length));
    },
    async markEmptied(nativeId) {
      await (await db()).put('bookmarkProvisional', true, EMPTIED + nativeId);
    },
  };
}
