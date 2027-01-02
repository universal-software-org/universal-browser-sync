// The history queue and mirror in IndexedDB (see `db.ts` for how the database is opened).
import { DEFAULT_NAME, openUbsDb } from './db';
import { decodeJson, encodeJson } from './bytes';
import { type QueueOpener, type QueueSealer, type SealedEntry, historyQueueKey } from './history-queue-key';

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

/** What is kept about one page besides the queue. */
export interface KnownHistory {
  /** Last known remote visits; undefined if the server has none. */
  mirror?: number[];
  synthetic: number[];
  deletedAt?: number;
}

/** History persistence used by the history collection; swappable in tests. Each call is about one
 *  transaction, which costs as much as hundreds of reads or writes in it: what handles many pages
 *  takes them all at once. */
export interface HistoryStore {
  putMirror(id: string, visits: number[]): Promise<void>;
  putMirrors(entries: Array<[id: string, visits: number[]]>): Promise<void>;
  clearMirror(): Promise<void>;
  /** False if nothing could be queued: there is no queue key yet. */
  markDirty(entry: DirtyHistoryEntry): Promise<boolean>;
  /** Like `markDirty` for each, in order. False if any couldn't be queued. */
  markAllDirty(entries: DirtyHistoryEntry[]): Promise<boolean>;
  /** Up to `limit` queued marks, merged per URL, in the order last marked. */
  dirty(limit: number, opener: QueueOpener): Promise<DirtyHistoryEntry[]>;
  clearDirty(entries: DirtyHistoryEntry[]): Promise<void>;
  /** When each URL with a deletion still queued, or cancelled by a later visit, was deleted (ms). */
  removals(opener: QueueOpener): Promise<Map<string, number>>;
  /** Empties the queue, for when history sync is switched off. */
  clearQueue(): Promise<void>;
  countDirty(): Promise<number>;
  /** What is known of each page, in the order asked. */
  known(ids: string[]): Promise<KnownHistory[]>;
  /** The server took these pages: mirrors their visits (none: forgets them), remembers their
   *  deletions, and drops what was held for the upload. */
  uploaded(pages: Array<{ id: string; visits: number[]; deletedAt?: number }>): Promise<void>;
  /** Remembers a deletion; an earlier one never replaces a later one. */
  putDeleted(id: string, at: number): Promise<void>;
  getSynthetic(id: string): Promise<number[]>;
  addSynthetic(id: string, times: number[]): Promise<void>;
  /** Noted before a change that would lose visits if the extension stopped partway. */
  putUnfinished(id: string, change: UnfinishedHistory): Promise<void>;
  unfinished(opener: QueueOpener): Promise<Array<[id: string, change: UnfinishedHistory]>>;
  /** The one for this page, if any. */
  unfinishedFor(id: string, opener: QueueOpener): Promise<UnfinishedHistory | undefined>;
  deleteUnfinished(id: string): Promise<void>;
}

/** Marks sealed and stored at a time. */
const MARKS_PER_WRITE = 1000;

/** What was sealed, or undefined if it can't be opened. */
async function tryOpen<T>(opener: QueueOpener, sealed: SealedEntry): Promise<T | undefined> {
  try {
    return decodeJson<T>(await opener.open(sealed));
  } catch {
    return undefined;
  }
}

/** A history store in the named database (tests use one per simulated device). */
export function createHistoryStore(dbName = DEFAULT_NAME, sealer: QueueSealer = historyQueueKey): HistoryStore {
  const db = () => openUbsDb(dbName);
  const markAllDirty = async (entries: DirtyHistoryEntry[]): Promise<boolean> => {
    let queued = true;
    // In parts, so that a long history isn't all sealed in memory before any of it is stored.
    for (let i = 0; i < entries.length; i += MARKS_PER_WRITE) {
      const marks = await Promise.all(
        entries.slice(i, i + MARKS_PER_WRITE).map(async (entry) => {
          const removedAt = entry.removed ? Date.now() : undefined;
          const { url, title, removed } = entry;
          return { removed, sealed: await sealer.seal(encodeJson({ url, title, removed, removedAt })) };
        }),
      );
      const tx = (await db()).transaction('historyDirty', 'readwrite');
      const puts = marks.flatMap(({ removed, sealed }) => {
        if (!sealed) {
          queued = false;
          return [];
        }
        // Removals get half-integer keys, so they can be found without opening every entry.
        return [tx.store.put(sealed, nextSeq() + (removed ? 0.5 : 0))];
      });
      await Promise.all([...puts, tx.done]);
    }
    return queued;
  };
  return {
    async putMirror(id, visits) {
      await (await db()).put('historyMirror', visits, id);
    },
    async putMirrors(entries) {
      const tx = (await db()).transaction('historyMirror', 'readwrite');
      await Promise.all([...entries.map(([id, visits]) => tx.store.put(visits, id)), tx.done]);
    },
    async clearMirror() {
      await (await db()).clear('historyMirror');
    },
    markDirty: (entry) => markAllDirty([entry]),
    markAllDirty,
    async dirty(limit, opener) {
      const tx = (await db()).transaction('historyDirty');
      const [keys, values] = await Promise.all([tx.store.getAllKeys(null, limit), tx.store.getAll(null, limit)]);
      const merged = new Map<string, DirtyHistoryEntry>();
      const unreadable: number[] = [];
      const marks = await Promise.all(values.map((sealed) => tryOpen<DirtyHistoryEntry>(opener, sealed)));
      for (const [i, seq] of keys.entries()) {
        const mark = marks[i];
        if (!mark) {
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
      const tx = (await db()).transaction('historyDirty');
      const keys = await tx.store.getAllKeys();
      const values = await Promise.all(keys.filter((k) => !Number.isInteger(k)).map((seq) => tx.store.get(seq)));
      const marks = await Promise.all(
        values.map((sealed) => (sealed ? tryOpen<DirtyHistoryEntry>(opener, sealed) : Promise.resolve(undefined))),
      );
      // In the order made, so the latest of a page's deletions counts. `dirty` drops the unreadable.
      return new Map(marks.flatMap((mark) => (mark ? [[mark.url, mark.removedAt ?? 0] as const] : [])));
    },
    async clearQueue() {
      await (await db()).clear('historyDirty');
      await (await db()).clear('historyUnfinished');
      await (await db()).clear('historyDeleted');
    },
    async countDirty() {
      return (await db()).count('historyDirty');
    },
    async known(ids) {
      const tx = (await db()).transaction(['historyMirror', 'historySynthetic', 'historyDeleted']);
      const [mirrors, synthetics, deletions] = [
        tx.objectStore('historyMirror'),
        tx.objectStore('historySynthetic'),
        tx.objectStore('historyDeleted'),
      ];
      return Promise.all(
        ids.map(async (id) => {
          const [mirror, synthetic, deletedAt] = await Promise.all([
            mirrors.get(id),
            synthetics.get(id),
            deletions.get(id),
          ]);
          return { mirror, synthetic: synthetic ?? [], deletedAt };
        }),
      );
    },
    async uploaded(pages) {
      const tx = (await db()).transaction(['historyMirror', 'historyDeleted', 'historyUnfinished'], 'readwrite');
      const mirrors = tx.objectStore('historyMirror');
      const deletions = tx.objectStore('historyDeleted');
      await Promise.all([
        ...pages.flatMap(
          ({ id, visits, deletedAt }): Array<Promise<unknown>> => [
            visits.length > 0 ? mirrors.put(visits, id) : mirrors.delete(id),
            ...(deletedAt === undefined
              ? []
              : [deletions.get(id).then((earlier) => deletions.put(Math.max(deletedAt, earlier ?? 0), id))]),
            tx.objectStore('historyUnfinished').delete(id),
          ],
        ),
        tx.done,
      ]);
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
    async unfinishedFor(id, opener) {
      const sealed = await (await db()).get('historyUnfinished', id);
      return sealed && tryOpen<UnfinishedHistory>(opener, sealed);
    },
    async deleteUnfinished(id) {
      await (await db()).delete('historyUnfinished', id);
    },
  };
}

export const idbHistoryStore: HistoryStore = createHistoryStore();
