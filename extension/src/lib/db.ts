// IndexedDB for per-record state that is too large for storage.local
// (which reads and writes whole values at once).
import { type DBSchema, type IDBPDatabase, openDB } from 'idb';

export interface DirtyHistoryEntry {
  url: string;
  title?: string;
  /** The URL was deleted locally; upload a deletion. */
  removed?: boolean;
  /** Changes on every mark, so clearing after an upload can't erase a newer mark. */
  seq?: number;
}

let seqCounter = 0;
function nextSeq(): number {
  seqCounter += 1;
  return Date.now() * 1000 + (seqCounter % 1000);
}

interface UbsDb extends DBSchema {
  /** Last known remote visit times per history record ID (descending, ms). */
  historyMirror: { key: string; value: number[] };
  /** Locally changed URLs awaiting upload, keyed by URL. */
  historyDirty: { key: string; value: DirtyHistoryEntry };
  /** Visit times (ms) that exist locally only because sync added them at sync
   *  time (Chrome cannot backdate visits); never uploaded. Keyed by URL. */
  historySynthetic: { key: string; value: number[] };
}

const DEFAULT_NAME = 'ubs';
const open = new Map<string, Promise<IDBPDatabase<UbsDb>>>();

export function openUbsDb(name = DEFAULT_NAME): Promise<IDBPDatabase<UbsDb>> {
  let db = open.get(name);
  if (db) return db;
  db = openDB<UbsDb>(name, 1, {
    upgrade(database, oldVersion) {
      if (oldVersion < 1) {
        database.createObjectStore('historyMirror');
        database.createObjectStore('historyDirty');
        database.createObjectStore('historySynthetic');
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
    async markDirty(entry) {
      const tx = (await db()).transaction('historyDirty', 'readwrite');
      const existing = await tx.store.get(entry.url);
      // A later visit cancels an earlier removal; keep the newest known title.
      const next = { url: entry.url, title: entry.title ?? existing?.title, removed: entry.removed || undefined };
      await tx.store.put({ ...next, seq: nextSeq() }, entry.url);
      await tx.done;
    },
    async dirty(limit) {
      return (await db()).getAll('historyDirty', undefined, limit);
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
