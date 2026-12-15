// The history queue and mirror in IndexedDB (see `db.ts` for how the database is opened).
import { DEFAULT_NAME, openUbsDb } from './db';
import { decodeJson, encodeJson } from './bytes';
import { type QueueOpener, type QueueSealer, historyQueueKey } from './history-queue-key';

export interface DirtyHistoryEntry {
  url: string;
  title?: string;
  /** The URL was deleted locally; upload a deletion. */
  removed?: boolean;
  /** When the latest queued deletion was made (ms), even if a later visit cancelled it; visits
   *  after it are not part of it. */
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

/** A change to one page's history that sync has begun. */
export interface UnfinishedHistory {
  url: string;
  /** The visits the page is to have when done. None: just be known to the browser. */
  visits: number[];
  title?: string;
  /** When this was noted (ms): a Chrome stand-in is stamped moments later. */
  at: number;
  /** The browser is done with; its visits (ones Chrome can't hold) are only waiting to be uploaded. */
  uploadOnly?: true;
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
  /** When each URL with a deletion still queued, or cancelled by a later visit, was deleted (ms). */
  removals(opener: QueueOpener): Promise<Map<string, number>>;
  /** Empties the queue, for when history sync is switched off. */
  clearQueue(): Promise<void>;
  countDirty(): Promise<number>;
  getDeleted(id: string): Promise<number | undefined>;
  /** Remembers a deletion; an earlier one never replaces a later one. */
  putDeleted(id: string, at: number): Promise<void>;
  getSynthetic(id: string): Promise<number[]>;
  addSynthetic(id: string, times: number[]): Promise<void>;
  /** Noted before a change that would lose visits if the extension stopped partway. */
  putUnfinished(id: string, change: UnfinishedHistory): Promise<void>;
  unfinished(opener: QueueOpener): Promise<Array<[id: string, change: UnfinishedHistory]>>;
  deleteUnfinished(id: string): Promise<void>;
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
      // Removals get half-integer keys, so they can be found without opening every entry.
      await (await db()).put('historyDirty', sealed, nextSeq() + (entry.removed ? 0.5 : 0));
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
          removedAt: mark.removedAt ?? earlier?.removedAt,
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
    async removals(opener) {
      const keys = await (await db()).getAllKeys('historyDirty');
      const removals = new Map<string, number>();
      for (const seq of keys.filter((k) => !Number.isInteger(k))) {
        const sealed = await (await db()).get('historyDirty', seq);
        if (!sealed) continue;
        let mark: DirtyHistoryEntry;
        try {
          mark = decodeJson<DirtyHistoryEntry>(await opener.open(sealed));
        } catch {
          continue; // `dirty` drops it
        }
        removals.set(mark.url, mark.removedAt ?? 0);
      }
      return removals;
    },
    async clearQueue() {
      await (await db()).clear('historyDirty');
      await (await db()).clear('historyUnfinished');
      await (await db()).clear('historyDeleted');
    },
    async countDirty() {
      return (await db()).count('historyDirty');
    },
    async getDeleted(id) {
      return (await db()).get('historyDeleted', id);
    },
    async putDeleted(id, at) {
      const tx = (await db()).transaction('historyDeleted', 'readwrite');
      await tx.store.put(Math.max(at, (await tx.store.get(id)) ?? 0), id);
      await tx.done;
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
    async putUnfinished(id, change) {
      const sealed = await sealer.seal(encodeJson(change));
      if (sealed) await (await db()).put('historyUnfinished', sealed, id);
    },
    async unfinished(opener) {
      const tx = (await db()).transaction('historyUnfinished');
      const [ids, values] = await Promise.all([tx.store.getAllKeys(), tx.store.getAll()]);
      const changes: Array<[string, UnfinishedHistory]> = [];
      for (const [i, id] of ids.entries()) {
        try {
          changes.push([id, decodeJson<UnfinishedHistory>(await opener.open(values[i]!))]);
        } catch {
          // Sealed to a key this device no longer has, as in `dirty`.
          await (await db()).delete('historyUnfinished', id);
        }
      }
      return changes;
    },
    async deleteUnfinished(id) {
      await (await db()).delete('historyUnfinished', id);
    },
  };
}

export const idbHistoryStore: HistoryStore = createHistoryStore();
