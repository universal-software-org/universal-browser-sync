// IndexedDB for per-record state that is too large for storage.local
// (which reads and writes whole values at once).
//
// Nothing here names a page or a bookmark in plaintext. Bookmark state is sealed under a key
// derived from the account key, since it is only touched while syncing. The history queue is
// written on every visit, locked or not, so its entries are sealed to a public key (see
// `history-queue-key.ts`). The history mirror and the list of synthetic visits are keyed by record
// ID, an HMAC of the URL, and hold only visit times.
import { type DBSchema, type IDBPDatabase, openDB } from 'idb';

import { decodeJson, encodeJson } from './bytes';
import { type QueueOpener, type QueueSealer, type SealedEntry, historyQueueKey } from './history-queue-key';

import type { BookmarkRecord } from '@/collections/bookmarks';
import type { CollectionKeys } from '@/crypto';

export interface DirtyHistoryEntry {
  url: string;
  title?: string;
  /** The URL was deleted locally; upload a deletion. */
  removed?: boolean;
  /** When the deletion was made (ms); visits after it are not part of it. */
  removedAt?: number;
  /** The queue keys this entry stands for, in the order marked. Clearing after an upload removes
   *  exactly these, so a mark made meanwhile stays queued. */
  seqs?: number[];
}

let lastSeq = 0;
function nextSeq(): number {
  lastSeq = Math.max(Date.now() * 1000, lastSeq + 1);
  return lastSeq;
}

interface UbsDb extends DBSchema {
  /** Last known remote visit times per history record ID (descending, ms). */
  historyMirror: { key: string; value: number[] };
  /** Local history changes awaiting upload, sealed, keyed by an increasing number. A URL marked
   *  again gets another entry; reads merge them. */
  historyDirty: { key: number; value: SealedEntry };
  /** Visit times (ms) that exist locally only because sync added them at sync
   *  time (Chrome cannot backdate visits); never uploaded. Keyed by record ID. */
  historySynthetic: { key: string; value: number[] };
  /** Sync GUID -> this browser's bookmark ID. */
  bookmarkMap: { key: string; value: string };
  /** GUIDs given to local items whose first upload has not succeeded; value unused. */
  bookmarkProvisional: { key: string; value: true };
  /** Sync GUID -> last known remote record (a sealed `BookmarkMirrorEntry`). */
  bookmarkMirror: { key: string; value: Uint8Array };
  /** Records pulled but not yet applied to the local tree (sealed; `null` = deleted). */
  bookmarkStaged: { key: string; value: Uint8Array };
}

export interface BookmarkMirrorEntry {
  record: BookmarkRecord;
  /** This browser cannot hold the item (e.g. separators in Chrome). */
  unrepresentable?: boolean;
}

const STORES = [
  'historyMirror',
  'historyDirty',
  'historySynthetic',
  'bookmarkMap',
  'bookmarkProvisional',
  'bookmarkMirror',
  'bookmarkStaged',
] as const satisfies readonly (keyof UbsDb)[];

const DEFAULT_NAME = 'ubs';
const open = new Map<string, Promise<IDBPDatabase<UbsDb>>>();

export function openUbsDb(name = DEFAULT_NAME): Promise<IDBPDatabase<UbsDb>> {
  let db = open.get(name);
  if (db) return db;
  // Pre-release, so there are no upgrades: a schema change starts over from an
  // empty database. The version only goes up.
  db = openDB<UbsDb>(name, 5, {
    upgrade(database) {
      for (const store of [...database.objectStoreNames]) database.deleteObjectStore(store);
      for (const store of STORES) database.createObjectStore(store);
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
  /** False if nothing could be queued: there is no queue key yet. */
  markDirty(entry: DirtyHistoryEntry): Promise<boolean>;
  /** Up to `limit` queued marks, merged per URL, in the order last marked. */
  dirty(limit: number, opener: QueueOpener): Promise<DirtyHistoryEntry[]>;
  clearDirty(entries: DirtyHistoryEntry[]): Promise<void>;
  /** Empties the queue, for when history sync is switched off. */
  clearQueue(): Promise<void>;
  countDirty(): Promise<number>;
  getSynthetic(id: string): Promise<number[]>;
  addSynthetic(id: string, times: number[]): Promise<void>;
}

/** A history store in the named database (tests use one per simulated device). */
export function createHistoryStore(dbName = DEFAULT_NAME, sealer: QueueSealer = historyQueueKey): HistoryStore {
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
      const sealed = await sealer.seal(
        encodeJson({
          url: entry.url,
          title: entry.title,
          removed: entry.removed,
          removedAt: entry.removed ? Date.now() : undefined,
        }),
      );
      if (!sealed) return false;
      await (await db()).put('historyDirty', sealed, nextSeq());
      return true;
    },
    async dirty(limit, opener) {
      const tx = (await db()).transaction('historyDirty');
      const [keys, values] = await Promise.all([tx.store.getAllKeys(null, limit), tx.store.getAll(null, limit)]);
      const merged = new Map<string, DirtyHistoryEntry>();
      const unreadable: number[] = [];
      for (const [i, seq] of keys.entries()) {
        let mark: DirtyHistoryEntry;
        try {
          mark = decodeJson<DirtyHistoryEntry>(await opener.open(values[i]!));
        } catch {
          // Sealed to a key this device no longer has (signed out meanwhile): it can never be read.
          unreadable.push(seq);
          continue;
        }
        const earlier = merged.get(mark.url);
        merged.delete(mark.url); // re-inserted last: the order follows the latest mark
        merged.set(mark.url, {
          url: mark.url,
          // A later visit cancels an earlier removal; keep the newest known title.
          title: mark.title ?? earlier?.title,
          removed: mark.removed || undefined,
          removedAt: mark.removed ? mark.removedAt : undefined,
          seqs: [...(earlier?.seqs ?? []), seq],
        });
      }
      if (unreadable.length > 0) {
        const write = (await db()).transaction('historyDirty', 'readwrite');
        await Promise.all([...unreadable.map((seq) => write.store.delete(seq)), write.done]);
      }
      return [...merged.values()];
    },
    async clearDirty(entries) {
      const tx = (await db()).transaction('historyDirty', 'readwrite');
      await Promise.all([...entries.flatMap((e) => (e.seqs ?? []).map((seq) => tx.store.delete(seq))), tx.done]);
    },
    async clearQueue() {
      await (await db()).clear('historyDirty');
    },
    async countDirty() {
      return (await db()).count('historyDirty');
    },
    async getSynthetic(id) {
      return (await (await db()).get('historySynthetic', id)) ?? [];
    },
    async addSynthetic(id, times) {
      const tx = (await db()).transaction('historySynthetic', 'readwrite');
      const existing = (await tx.store.get(id)) ?? [];
      await tx.store.put([...new Set([...existing, ...times])].slice(-20), id);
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
  /** GUIDs given to items not yet uploaded: they may still be adopted into a remote record. */
  provisional(): Promise<Set<string>>;
  setProvisional(guid: string, on: boolean): Promise<void>;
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
      return new Set((await (await db()).getAllKeys('bookmarkProvisional')) as string[]);
    },
    async setProvisional(guid, on) {
      if (on) await (await db()).put('bookmarkProvisional', true, guid);
      else await (await db()).delete('bookmarkProvisional', guid);
    },
  };
}
