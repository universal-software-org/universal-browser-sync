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

/** Bookmark persistence used by the bookmarks collection; swappable in tests. */
export interface BookmarkStore {
  stage(guid: string, record: BookmarkRecord | null): Promise<void>;
  allStaged(): Promise<Map<string, BookmarkRecord | null>>;
  clearStaged(): Promise<void>;
  allMirror(): Promise<Map<string, BookmarkMirrorEntry>>;
  putMirror(guid: string, entry: BookmarkMirrorEntry): Promise<void>;
  deleteMirror(guid: string): Promise<void>;
  clearMirror(): Promise<void>;
  allMap(): Promise<Map<string, string>>;
  setMap(guid: string, nativeId: string): Promise<void>;
  deleteMap(guid: string): Promise<void>;
  /** GUIDs given to items not yet uploaded: they may still be adopted into a remote record. */
  provisional(): Promise<Set<string>>;
  setProvisional(guid: string, on: boolean): Promise<void>;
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
  return {
    async stage(guid, record) {
      await (await db()).put('bookmarkStaged', seal('staged', guid, record), guid);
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
    async deleteMirror(guid) {
      await (await db()).delete('bookmarkMirror', guid);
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
    async deleteMap(guid) {
      await (await db()).delete('bookmarkMap', guid);
      await (await db()).delete('bookmarkProvisional', guid);
    },
    async provisional() {
      const keys = (await (await db()).getAllKeys('bookmarkProvisional')) as string[];
      return new Set(keys.filter((k) => !k.startsWith('#')));
    },
    async setProvisional(guid, on) {
      if (on) await (await db()).put('bookmarkProvisional', true, guid);
      else await (await db()).delete('bookmarkProvisional', guid);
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
