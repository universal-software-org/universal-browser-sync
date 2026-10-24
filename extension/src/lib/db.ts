// IndexedDB for per-record state that is too large for storage.local
// (which reads and writes whole values at once).
import { type DBSchema, type IDBPDatabase, openDB } from 'idb';

import type { BookmarkRecord } from '@/collections/bookmarks';

export interface DirtyHistoryEntry {
  url: string;
  title?: string;
  /** The URL was deleted locally; upload a deletion. */
  removed?: boolean;
  /** Increases on every mark: entries upload in this order, and clearing after
   *  an upload can't erase a newer mark. */
  seq?: number;
}

let lastSeq = 0;
function nextSeq(): number {
  lastSeq = Math.max(Date.now() * 1000, lastSeq + 1);
  return lastSeq;
}

interface UbsDb extends DBSchema {
  /** Last known remote visit times per history record ID (descending, ms). */
  historyMirror: { key: string; value: number[] };
  /** Locally changed URLs awaiting upload, keyed by URL, in the order marked. */
  historyDirty: { key: string; value: DirtyHistoryEntry; indexes: { seq: number } };
  /** Visit times (ms) that exist locally only because sync added them at sync
   *  time (Chrome cannot backdate visits); never uploaded. Keyed by URL. */
  historySynthetic: { key: string; value: number[] };
  /** Sync GUID -> this browser's bookmark ID. */
  bookmarkMap: { key: string; value: string };
  /** Sync GUID -> last known remote record. */
  bookmarkMirror: { key: string; value: BookmarkMirrorEntry };
  /** Records pulled but not yet applied to the local tree; `null` = deleted. */
  bookmarkStaged: { key: string; value: BookmarkRecord | null };
}

export interface BookmarkMirrorEntry {
  record: BookmarkRecord;
  /** This browser cannot hold the item (e.g. separators in Chrome). */
  unrepresentable?: boolean;
}

const DEFAULT_NAME = 'ubs';
const open = new Map<string, Promise<IDBPDatabase<UbsDb>>>();

export function openUbsDb(name = DEFAULT_NAME): Promise<IDBPDatabase<UbsDb>> {
  let db = open.get(name);
  if (db) return db;
  db = openDB<UbsDb>(name, 3, {
    upgrade(database, oldVersion, _newVersion, transaction) {
      if (oldVersion < 1) {
        database.createObjectStore('historyMirror');
        database.createObjectStore('historyDirty');
        database.createObjectStore('historySynthetic');
      }
      if (oldVersion < 2) {
        database.createObjectStore('bookmarkMap');
        database.createObjectStore('bookmarkMirror');
        database.createObjectStore('bookmarkStaged');
      }
      if (oldVersion < 3) {
        transaction.objectStore('historyDirty').createIndex('seq', 'seq');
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

/** History persistence used by the history collection; swappable in tests. */
export interface HistoryStore {
  getMirror(id: string): Promise<number[] | undefined>;
  putMirror(id: string, visits: number[]): Promise<void>;
  deleteMirror(id: string): Promise<void>;
  clearMirror(): Promise<void>;
  markDirty(entry: DirtyHistoryEntry): Promise<void>;
  dirty(limit: number): Promise<DirtyHistoryEntry[]>;
  /** Clears entries that are unchanged since they were read. */
  clearDirty(entries: DirtyHistoryEntry[]): Promise<void>;
  countDirty(): Promise<number>;
  getSynthetic(url: string): Promise<number[]>;
  addSynthetic(url: string, times: number[]): Promise<void>;
}

/** A history store in the named database (tests use one per simulated device). */
export function createHistoryStore(dbName = DEFAULT_NAME): HistoryStore {
  const db = () => openUbsDb(dbName);
  return {
    async getMirror(id) {
      return (await db()).get('historyMirror', id);
    },
    async putMirror(id, visits) {
      await (await db()).put('historyMirror', visits, id);
    },
    async deleteMirror(id) {
      await (await db()).delete('historyMirror', id);
    },
    async clearMirror() {
      await (await db()).clear('historyMirror');
    },
    async markDirty(entry) {
      const tx = (await db()).transaction('historyDirty', 'readwrite');
      const existing = await tx.store.get(entry.url);
      // A later visit cancels an earlier removal; keep the newest known title.
      const next = { url: entry.url, title: entry.title ?? existing?.title, removed: entry.removed || undefined };
      await tx.store.put({ ...next, seq: nextSeq() }, entry.url);
      await tx.done;
    },
    async dirty(limit) {
      return (await db()).getAllFromIndex('historyDirty', 'seq', undefined, limit);
    },
    async clearDirty(entries) {
      const tx = (await db()).transaction('historyDirty', 'readwrite');
      for (const e of entries) {
        const current = await tx.store.get(e.url);
        if (current && current.seq === e.seq) await tx.store.delete(e.url);
      }
      await tx.done;
    },
    async countDirty() {
      return (await db()).count('historyDirty');
    },
    async getSynthetic(url) {
      return (await (await db()).get('historySynthetic', url)) ?? [];
    },
    async addSynthetic(url, times) {
      const tx = (await db()).transaction('historySynthetic', 'readwrite');
      const existing = (await tx.store.get(url)) ?? [];
      await tx.store.put([...new Set([...existing, ...times])].slice(-20), url);
      await tx.done;
    },
  };
}

export const idbHistoryStore: HistoryStore = createHistoryStore();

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
}

async function allEntries<K extends 'bookmarkMap' | 'bookmarkMirror' | 'bookmarkStaged'>(
  db: IDBPDatabase<UbsDb>,
  store: K,
): Promise<Map<string, UbsDb[K]['value']>> {
  const tx = db.transaction(store);
  const [keys, values] = await Promise.all([tx.store.getAllKeys(), tx.store.getAll()]);
  return new Map(keys.map((k, i) => [k as string, values[i]!]));
}

export function createBookmarkStore(dbName = DEFAULT_NAME): BookmarkStore {
  const db = () => openUbsDb(dbName);
  return {
    async stage(guid, record) {
      await (await db()).put('bookmarkStaged', record, guid);
    },
    async allStaged() {
      return allEntries(await db(), 'bookmarkStaged');
    },
    async clearStaged() {
      await (await db()).clear('bookmarkStaged');
    },
    async allMirror() {
      return allEntries(await db(), 'bookmarkMirror');
    },
    async putMirror(guid, entry) {
      await (await db()).put('bookmarkMirror', entry, guid);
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
    },
  };
}

export const idbBookmarkStore: BookmarkStore = createBookmarkStore();
