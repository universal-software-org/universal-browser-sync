// Generic sync loop shared by every collection:
//
//   1. pull: fetch records changed after our cursor, decrypt, hand to the collection
//   2. collect local changes from the collection
//   3. push: encrypt and upload with X-If-Unmodified-Since = the collection's
//      last-modified time from the pull
//   4. on 412 (another device wrote in between), go back to 1
//
// A successful conditional upload proves nothing else was written since our
// pull, so the cursor can jump past our own upload instead of downloading it.
// For the same reason a sync after a local change can upload first and pull
// only on a 412, as long as the last pull reached the end of the collection.
//
// The server forgets tombstones after a while. If it has forgotten some this
// device never read, the pull starts over from the beginning, and afterwards
// the collection learns every ID the server still has, so it can drop the rest.
//
// A server restored from a backup starts a new epoch. A device that had read
// past the restored state holds writes the server lost: the collection forgets
// what it believed the server had, the pull starts over, and everything local
// is uploaded again. A device that hadn't read that far lost nothing: it goes on,
// or starts its pull over if the restore came partway through one.
//
// A pull trusts the server only so far: pages larger than asked for, more
// restarts than a restore explains, or a feed that never ends stop the sync
// with an error rather than letting a hostile server keep the device busy.
import {
  ApiError,
  type RecordChange,
  type RecordPage,
  type RecordQuery,
  type RecordUpload,
  type UploadResult,
} from '@/api/client';
import type { AccountKey, CollectionKeys } from '@/crypto';
import { KeyedSerial, Serial } from '@/lib/serial';
import { decodeJson, encodeJson } from '@/lib/bytes';

/** Position in a collection's change feed, persisted between syncs. */
export interface Cursor {
  since: number;
  afterId?: string;
  /** Collection last-modified time at the last pull or push; the upload precondition. */
  lastModified: number;
  /**
   * The last pull reached the end of the collection (or we uploaded since), so
   * nothing up to `lastModified` is unread.
   */
  complete: boolean;
  /** A pull from the start is under way; if interrupted, it starts over. */
  full?: boolean;
  /**
   * How far had been read before a pull from the start. A restore that lost any of that must still
   * be noticed, or the pull would take the lost records for deletions.
   */
  readBefore?: number;
  /** The server's epoch when this cursor was saved; it changes on a restore. */
  epoch?: string;
}

export interface SyncOptions {
  /**
   * Asked once the collection's turn comes: false skips the sync. For a collection switched off
   * while this sync waited behind others, whose state was forgotten meanwhile and must stay so.
   */
  stillWanted?: () => Promise<boolean>;
  /**
   * Upload local changes before pulling, and pull only if another device wrote
   * since our cursor (412). With nothing to upload, makes no request at all.
   * For syncs after a local change; remote changes need a pull anyway.
   */
  uploadFirst?: boolean;
  /**
   * Another device wrote, so this sync pulls first whatever `uploadFirst` says. The change itself, if
   * the push channel brought it along, takes the place of the pull if it starts where our cursor is.
   */
  offered?: RecordChange | null;
}

export interface Incoming {
  id: string;
  modified: number;
  schema: number;
  deleted: boolean;
  /** Parsed JSON payload; `null` for tombstones. */
  data: unknown;
}

export interface Outgoing {
  id: string;
  /** JSON-serializable payload; `null` uploads a tombstone. */
  data: unknown;
  ttlSecs?: number;
}

export interface Collection {
  readonly name: string;
  /** Payload schema version, bound into each record's encryption. */
  readonly schema: number;
  /** True for collections that only upload this device's own records (never pulled). */
  readonly publishOnly?: boolean;
  applyIncoming(records: Incoming[]): Promise<void>;
  collectOutgoing(): Promise<Outgoing[]>;
  onUploaded(records: Outgoing[], modified: number): Promise<void>;
  /**
   * The next page is the first of a pull from the start, which lists everything the server has:
   * drop whatever was received and not yet merged, or a record the server no longer has stays.
   */
  discardIncoming?(): Promise<void>;
  /**
   * After a pull from the start: `live` holds the ID of every record the server
   * has that isn't a tombstone. Anything else the collection remembers was
   * deleted, possibly with a tombstone the server has since forgotten.
   */
  reconcile?(live: Set<string>, deleted: Set<string>): Promise<void>;
  /**
   * The server was restored from a backup and lost writes this device relies
   * on: forget what the server was believed to hold, so the next upload sends
   * everything again and the pull from the start that follows deletes nothing.
   */
  forgetRemote?(): Promise<void>;
}

export interface RecordApi {
  getRecords(collection: string, query: RecordQuery): Promise<RecordPage>;
  uploadRecords(collection: string, records: RecordUpload[], ifUnmodifiedSince?: number): Promise<UploadResult>;
}

export interface CursorStore {
  get(collection: string): Promise<Cursor | undefined>;
  set(collection: string, cursor: Cursor): Promise<void>;
}

export interface SyncResult {
  downloaded: number;
  uploaded: number;
  /** Records skipped because they failed to decrypt or parse. */
  undecryptable: number;
  conflicts: number;
}

export interface EngineOptions {
  pageSize?: number;
  batchSize?: number;
  maxConflictRetries?: number;
  /** Pages one pull reads before giving up: 10,000 holds 10 million records at the default page size. */
  maxPages?: number;
}

/** Times one pull may start over (a restore, forgotten tombstones) before giving up. */
const MAX_RESTARTS = 3;

export class SyncConflictError extends Error {
  constructor(collection: string) {
    super(`${collection}: gave up after repeated concurrent writes`);
    this.name = 'SyncConflictError';
  }
}

/** Syncs of the same collection take turns. */
const locks = new KeyedSerial();

/** Runs `fn` when no sync of the collection is running, and keeps syncs of it out meanwhile. For
 *  changes to the state a sync reads and writes, such as forgetting it when the collection is
 *  switched off: done mid-sync, they leave the sync's uploads and the cleared state disagreeing. */
export function whileNotSyncing<T>(collection: string, fn: () => Promise<T>): Promise<T> {
  return locks.run(`/${collection}`, fn);
}

export class SyncEngine {
  private readonly pageSize: number;
  private readonly batchSize: number;
  private readonly maxConflictRetries: number;
  private readonly maxPages: number;

  constructor(
    private readonly api: RecordApi,
    private readonly accountKey: AccountKey,
    private readonly cursors: CursorStore,
    options: EngineOptions = {},
    /** Distinguishes engines that must not share locks (e.g. two test devices). */
    private readonly lockScope = '',
  ) {
    this.pageSize = options.pageSize ?? 1000;
    this.batchSize = options.batchSize ?? 500;
    this.maxConflictRetries = options.maxConflictRetries ?? 5;
    this.maxPages = options.maxPages ?? 10_000;
  }

  sync(collection: Collection, options: SyncOptions = {}): Promise<SyncResult> {
    return locks.run(`${this.lockScope}/${collection.name}`, () => this.syncLocked(collection, options));
  }

  private async syncLocked(collection: Collection, options: SyncOptions): Promise<SyncResult> {
    const keys = this.accountKey.collection(collection.name);
    const result: SyncResult = { downloaded: 0, uploaded: 0, undecryptable: 0, conflicts: 0 };
    try {
      if (options.stillWanted && !(await options.stillWanted())) return result;
      if (collection.publishOnly) {
        const cursor = (await this.cursors.get(collection.name)) ?? FROM_START;
        await this.push(collection, keys, cursor, result, false);
        return result;
      }
      const cursor =
        options.uploadFirst && options.offered === undefined ? await this.cursors.get(collection.name) : undefined;
      if (cursor?.complete) {
        try {
          await this.push(collection, keys, cursor, result);
          return result;
        } catch (err) {
          if (!(err instanceof ApiError && err.status === 412)) throw err;
          result.conflicts += 1;
        }
      }
      let { offered } = options;
      for (;;) {
        const cursor = await this.pull(collection, keys, result, offered);
        offered = undefined;
        try {
          await this.push(collection, keys, cursor, result);
          return result;
        } catch (err) {
          if (!(err instanceof ApiError && err.status === 412)) throw err;
          result.conflicts += 1;
          if (result.conflicts > this.maxConflictRetries) throw new SyncConflictError(collection.name);
        }
      }
    } finally {
      keys.free();
    }
  }

  private async pull(
    collection: Collection,
    keys: CollectionKeys,
    result: SyncResult,
    offered?: RecordChange | null,
  ): Promise<Cursor> {
    let cursor = (await this.cursors.get(collection.name)) ?? FROM_START;
    // In one epoch timestamps only grow, so where a complete cursor stands says all of what was read.
    const known = offered && cursorPhase(cursor) === 'complete' && cursor.epoch === offered.page.epoch;
    if (known && cursor.lastModified >= offered.page.last_modified) return cursor;
    let brought = known && cursor.lastModified === offered.since ? offered.page : undefined;
    // The IDs seen so far live only in memory, so an interrupted full pull restarts.
    if (cursorPhase(cursor) === 'fresh') cursor = startingOver(cursor, cursor.epoch);
    const live = new Set<string>();
    const deleted = new Set<string>();
    let pages = 0;
    let restarts = 0;
    for (;;) {
      if (++pages > this.maxPages) throw new Error(`${collection.name}: server sent more than ${this.maxPages} pages`);
      if (cursor.since === 0 && cursor.afterId === undefined) await collection.discardIncoming?.();
      const page =
        brought ??
        (await this.api.getRecords(collection.name, {
          since: cursor.since,
          after_id: cursor.afterId,
          limit: this.pageSize,
        }));
      brought = undefined;
      if (page.records.length > this.pageSize) {
        throw new Error(`${collection.name}: server sent more records than asked for`);
      }
      const restart = restartFor(cursor, page);
      if (restart) {
        if (++restarts > MAX_RESTARTS) throw new Error(`${collection.name}: server restarted the pull too often`);
        if (restart.forgetRemote) await collection.forgetRemote?.();
        cursor = restart.cursor;
        await this.cursors.set(collection.name, cursor);
        // The read starts over and drops what it staged, so what it saw so far no longer counts:
        // a tombstone purged since would still be taken for a deletion already handled.
        live.clear();
        deleted.clear();
        continue;
      }

      // Undecryptable records still exist, so they count as live.
      for (const r of page.records) (r.deleted ? deleted : live).add(r.id);
      const { incoming, undecryptable } = decryptRecords(keys, page.records);
      result.undecryptable += undecryptable;
      if (incoming.length > 0) await collection.applyIncoming(incoming);
      result.downloaded += incoming.length;

      if (!page.next && cursor.full) await collection.reconcile?.(live, deleted);

      const next = nextCursor(cursor, page);
      if (page.next && !cursorAdvanced(cursor, next)) {
        throw new Error(`${collection.name}: server page cursor did not advance`);
      }
      // Persist after applying each page, so an interrupted sync resumes here.
      await this.cursors.set(collection.name, next);
      cursor = next;
      if (!page.next) return cursor;
    }
  }

  private async push(
    collection: Collection,
    keys: CollectionKeys,
    cursor: Cursor,
    result: SyncResult,
    conditional = true,
  ): Promise<void> {
    const outgoing = await collection.collectOutgoing();
    for (let i = 0; i < outgoing.length; i += this.batchSize) {
      const batch = outgoing.slice(i, i + this.batchSize);
      const uploads: RecordUpload[] = batch.map((r) => ({
        id: r.id,
        schema: collection.schema,
        deleted: r.data === null,
        payload: r.data === null ? new Uint8Array() : keys.encrypt(r.id, collection.schema, encodeJson(r.data)),
        ttl_secs: r.ttlSecs ?? null,
      }));
      const { modified } = await this.api.uploadRecords(
        collection.name,
        uploads,
        conditional ? cursor.lastModified : undefined,
      );
      cursor = { since: modified, lastModified: modified, complete: true, epoch: cursor.epoch };
      // Before the cursor moves past these records: a crash between the two re-runs this
      // (it is idempotent) instead of losing track of what was uploaded.
      await collection.onUploaded(batch, modified);
      await this.cursors.set(collection.name, cursor);
      result.uploaded += batch.length;
    }
  }
}

/**
 * Where a collection's pull stands, which the cursor's optional fields encode:
 * - `fresh`: a pull from the start is under way (`full`) or nothing was read yet. Its IDs live only in memory, so it starts over.
 * - `resuming`: an incremental pull was interrupted part-way through the feed; it carries on from `since`/`afterId`.
 * - `complete`: the last pull reached the end, or we uploaded since; only changes after `since` are unread.
 */
export type CursorPhase = 'fresh' | 'resuming' | 'complete';

export function cursorPhase(cursor: Cursor): CursorPhase {
  if (cursor.full || (cursor.since === 0 && cursor.afterId === undefined)) return 'fresh';
  return cursor.complete ? 'complete' : 'resuming';
}

const FROM_START: Cursor = { since: 0, lastModified: 0, complete: false, full: true };

/** The most this device has read, counting what was read before a pull from the start. */
function mostRead(cursor: Cursor): number {
  return Math.max(readUpTo(cursor), cursor.readBefore ?? 0);
}

/** A cursor to pull from the start with, when nothing read before it is known to be lost. */
function startingOver(cursor: Cursor, epoch: string | undefined): Cursor {
  const readBefore = mostRead(cursor);
  return { ...FROM_START, epoch, ...(readBefore > 0 && { readBefore }) };
}

/**
 * Whether a page shows the pull must start over, and from which cursor: the server's epoch
 * changed (restored from a backup), the collection is older than what was already read (emptied or
 * restored without a new epoch), or tombstones were purged past the cursor. `forgetRemote` says this
 * device's copy of what the server had is no longer valid.
 */
function restartFor(cursor: Cursor, page: RecordPage): { cursor: Cursor; forgetRemote: boolean } | null {
  const fromStart = { ...FROM_START, epoch: page.epoch };
  if (cursor.epoch !== undefined && cursor.epoch !== page.epoch) {
    if (mostRead(cursor) > page.restored_until) return { cursor: fromStart, forgetRemote: true };
    // Nothing read was lost, but partway through the feed an older record can have come back
    // behind the cursor.
    if (!cursor.complete && cursor.since > 0) {
      return { cursor: startingOver(cursor, page.epoch), forgetRemote: false };
    }
    return { cursor: { ...cursor, epoch: page.epoch }, forgetRemote: false };
  }
  if (!cursor.full && cursor.epoch !== undefined && page.last_modified < readUpTo(cursor)) {
    // Records this device has already seen are no longer there.
    return { cursor: fromStart, forgetRemote: true };
  }
  if (!cursor.full && page.tombstones_purged_until > readUpTo(cursor))
    return { cursor: startingOver(cursor, page.epoch), forgetRemote: false };
  return null;
}

/** Where the pull stands after applying `page`. */
function nextCursor(cursor: Cursor, page: RecordPage): Cursor {
  if (page.next) {
    return {
      since: page.next.since,
      afterId: page.next.after_id,
      lastModified: page.last_modified,
      complete: false,
      ...(cursor.full && { full: true }),
      ...(cursor.readBefore && { readBefore: cursor.readBefore }),
      epoch: page.epoch,
    };
  }
  const last = page.records.at(-1);
  return {
    since: last ? last.modified : cursor.since,
    afterId: last ? last.id : cursor.afterId,
    lastModified: page.last_modified,
    complete: true,
    epoch: page.epoch,
  };
}

/** Everything up to this time has been read. */
function readUpTo(cursor: Cursor): number {
  return cursor.complete ? cursor.lastModified : cursor.since;
}

function cursorAdvanced(prev: Cursor, next: Cursor): boolean {
  if (next.since !== prev.since) return next.since > prev.since;
  return (next.afterId ?? '') > (prev.afterId ?? '');
}

/**
 * Decrypts and parses a page of records. A record we can't read (corrupt, or written by a newer
 * client with another key) is counted and skipped, so it can't wedge the whole collection.
 */
export function decryptRecords(
  keys: CollectionKeys,
  records: RecordPage['records'],
): { incoming: Incoming[]; undecryptable: number } {
  const incoming: Incoming[] = [];
  let undecryptable = 0;
  for (const r of records) {
    try {
      const data = r.deleted ? null : decodeJson(keys.decrypt(r.id, r.schema, r.payload));
      incoming.push({ id: r.id, modified: r.modified, schema: r.schema, deleted: r.deleted, data });
    } catch {
      undecryptable += 1;
    }
  }
  return { incoming, undecryptable };
}

/** The cursors of all collections share one storage item, so their updates take turns: each reads the whole map and writes it back. */
const cursorWrites = new Serial();

/** Cursor store backed by a single storage item holding a map. */
export function storageCursorStore(item: {
  getValue(): Promise<Record<string, Cursor>>;
  setValue(v: Record<string, Cursor>): Promise<void>;
}): CursorStore {
  return {
    async get(name) {
      return (await item.getValue())[name];
    },
    set(name, cursor) {
      return cursorWrites.run(async () => item.setValue({ ...(await item.getValue()), [name]: cursor }));
    },
  };
}

/** Drops one collection's cursor from the item, in turn with the writes of `storageCursorStore`. */
export function forgetStoredCursor(
  item: {
    getValue(): Promise<Record<string, Cursor>>;
    setValue(v: Record<string, Cursor>): Promise<void>;
  },
  name: string,
): Promise<void> {
  return cursorWrites.run(async () => {
    const { [name]: _, ...rest } = await item.getValue();
    await item.setValue(rest);
  });
}
