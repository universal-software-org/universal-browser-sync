// Browsing history: one record per URL, ID = HMAC(URL) so devices agree on
// IDs without the server learning URLs. A record holds the URL's title and its
// most recent visit times across all devices.
//
// Uploads merge local visits with the last known remote visits (kept in the
// mirror), because a device's local history may lack other devices' visits:
// Chrome cannot insert a visit with a past timestamp, so remote visits are
// added there at most once per URL, just to make it known to the address bar.
// Firefox replays each remote visit at its real time.
//
// Deletions travel as encrypted records with `deletedAt` (not server tombstones), so receivers
// learn which URL to delete. Visits made since are listed beside it, and every later upload keeps
// it, so a device that missed the deletion still applies it.
import { HISTORY_TITLE_MAX } from '@/lib/limits';
import type { DirtyHistoryEntry, HistoryStore, UnfinishedHistory } from '@/lib/history-store';
import type { QueueOpener } from '@/lib/history-queue-key';
import type { Collection, Incoming, Outgoing } from '@/sync/engine';

import { isSyncableUrl } from './tabs';

export const HISTORY_SCHEMA = 1;
const DAY_MS = 24 * 3600 * 1000;
/** Chrome keeps 90 days of history, so syncing more there gains nothing. */
export const HISTORY_WINDOW_MS = 90 * DAY_MS;

/** How far back history syncs: as long as the server keeps records, but at most 90 days where
 *  visits can't be backdated (Chrome), since older ones would show up as visited today. */
export function historyWindowMs(retentionDays: number, canSetVisitTime: boolean): number {
  const retention = Math.max(1, retentionDays) * DAY_MS;
  return canSetVisitTime ? retention : Math.min(retention, HISTORY_WINDOW_MS);
}
const MAX_VISITS = 20;
/** Visits this soon after a deletion are taken to be part of it, for devices whose clocks differ. */
const DELETION_SKEW_MS = 5 * 60 * 1000;
/** How soon after a change is noted Chrome stamps the stand-in visit it makes. */
const STAND_IN_SLACK_MS = 10_000;
/** Bounds one sync's work; the rest goes in the next sync. */
const MAX_OUTGOING = 2000;

export interface HistoryRecord {
  url: string;
  title: string;
  /** Visit times in ms, newest first. None if the page was deleted and not visited since. */
  visits: number[];
  /** When it was last deleted (ms): earlier visits not listed here are to be removed. */
  deletedAt?: number;
}

/** The parts of `browser.history` the collection uses. */
export interface HistoryApi {
  getVisits(details: { url: string }): Promise<Array<{ visitTime?: number }>>;
  addUrl(details: { url: string; title?: string; visitTime?: number }): Promise<void>;
  deleteUrl(details: { url: string }): Promise<void>;
}

/** Swallows the browser events our own writes cause, so they aren't
 *  re-uploaded. Each write expects exactly one event, so it holds one token;
 *  a real user visit to the same URL right afterwards still counts. Tokens
 *  expire in case the browser never fires the event. */
export class EchoGuard {
  private readonly tokens = new Map<string, { count: number; until: number }>();

  constructor(private readonly windowMs = 10_000) {}

  /** Call before a write that will fire one history event for `url`. */
  expect(url: string): void {
    const now = Date.now();
    const live = this.tokens.get(url);
    const count = live && live.until >= now ? live.count : 0;
    this.tokens.set(url, { count: count + 1, until: now + this.windowMs });
  }

  /** True (and uses up a token) if this event was caused by our own write. */
  consume(url: string): boolean {
    const t = this.tokens.get(url);
    if (!t) return false;
    if (t.until < Date.now()) {
      this.tokens.delete(url);
      return false;
    }
    if (--t.count <= 0) this.tokens.delete(url);
    return true;
  }
}

export interface HistoryDeps {
  history: HistoryApi;
  store: HistoryStore;
  /** Opens the sealed queue; made for each sync, while unlocked. */
  opener: QueueOpener;
  recordId(url: string): string;
  guard: EchoGuard;
  /** Firefox can add visits at past times; Chrome cannot. */
  canSetVisitTime: boolean;
  /** Queues all local history in the sync window for upload. */
  queueAll(): Promise<unknown>;
  /** How far back history syncs (see `historyWindowMs`); 90 days if not given. */
  windowMs?: number;
  now?(): number;
}

export class HistoryCollection implements Collection {
  readonly name = 'history';
  readonly schema = HISTORY_SCHEMA;
  /** record ID -> dirty entry and visits for the batch being uploaded. */
  private pending = new Map<string, { entry: DirtyHistoryEntry; visits: number[]; deletedAt?: number }>();

  constructor(private readonly deps: HistoryDeps) {}

  private now(): number {
    return (this.deps.now ?? Date.now)();
  }

  private get windowMs(): number {
    return this.deps.windowMs ?? HISTORY_WINDOW_MS;
  }

  async applyIncoming(records: Incoming[]): Promise<void> {
    const cutoff = this.now() - this.windowMs;
    const removals = await this.deps.store.removals(this.deps.opener);
    await this.finishInterrupted(removals);
    for (const r of records) {
      // A server tombstone carries no URL, so there is nothing to do with one.
      const rec = r.deleted || r.schema !== HISTORY_SCHEMA ? null : parseHistoryRecord(r.data);
      // The ID must match the URL, or another client is confused (or hostile).
      if (!rec || this.deps.recordId(rec.url) !== r.id) continue;

      try {
        if (rec.deletedAt !== undefined) await this.applyDeletion(r.id, rec, rec.deletedAt);
        await this.applyVisits(r.id, rec, cutoff, removals.get(rec.url));
      } catch (err) {
        // The browser refuses some URLs (internal schemes, odd times). One page
        // it won't record must not stop the rest of the history, or bookmarks.
        // The record ID, not the URL, so browsing history stays out of logs.
        console.warn('[ubs] could not apply history record', r.id, err);
      }
    }
  }

  /**
   * Removes the visits a deletion covers: those made before it that the record doesn't list. Visits
   * just after the deletion count as part of it, since the two devices' clocks may differ. The
   * browser can only delete a URL's whole history, so the other visits are put back afterwards.
   * Chrome's stand-in visits are not real ones.
   */
  private async applyDeletion(id: string, rec: HistoryRecord, deletedAt: number): Promise<void> {
    await this.deps.store.putDeleted(id, deletedAt);
    const synthetic = new Set(await this.deps.store.getSynthetic(id));
    const held = (await this.unfinished()).get(id)?.visits ?? [];
    const local = await localVisits(this.deps.history, rec.url);
    const real = mergeVisits(local, held).filter((t) => !synthetic.has(t));
    const listed = new Set(rec.visits);
    const keep = real.filter((t) => listed.has(t) || t > deletedAt + DELETION_SKEW_MS);
    // With nothing left of the page, a stand-in for it goes too.
    const gone = keep.length === 0 && rec.visits.length === 0 && local.length > 0;
    if (keep.length === real.length && !gone) return;

    // Chrome puts nothing back at its old time; what the server lacks is held for upload instead.
    const visits = this.deps.canSetVisitTime ? keep : keep.filter((t) => !listed.has(t));
    const putBack = keep.length > 0 ? { url: rec.url, visits, at: this.now() } : null;
    if (putBack) await this.deps.store.putUnfinished(id, putBack);
    else await this.deps.store.deleteUnfinished(id);
    this.deps.guard.expect(rec.url);
    await this.deps.history.deleteUrl({ url: rec.url });
    if (putBack) await this.finish(id, putBack);
  }

  private async unfinished(): Promise<Map<string, UnfinishedHistory>> {
    return new Map(await this.deps.store.unfinished(this.deps.opener));
  }

  /** Adds to the browser what an unfinished change is still missing. */
  private async finish(id: string, change: UnfinishedHistory): Promise<void> {
    const { url, visits, title, at } = change;
    let local = await localVisits(this.deps.history, url);
    if (this.deps.canSetVisitTime) {
      for (const visitTime of visits.filter((t) => !local.includes(t))) {
        this.deps.guard.expect(url);
        await this.deps.history.addUrl({ url, title, visitTime });
      }
    } else {
      // Chrome can't backdate: one visit stamped now makes the page known.
      const adding = local.length === 0;
      if (adding) {
        // Noted again: this may be finishing a change made long ago, and be stopped too.
        await this.deps.store.putUnfinished(id, { ...change, at: this.now() });
        this.deps.guard.expect(url);
        await this.deps.history.addUrl({ url, title });
        local = await localVisits(this.deps.history, url);
      }
      // That stand-in is never uploaded as real. If it was there already, the extension stopped
      // after adding it, unless the earliest visit is from another time: then it is the person's.
      const first = Math.min(...local);
      if (local.length > 0 && (adding || Math.abs(first - at) <= STAND_IN_SLACK_MS)) {
        await this.deps.store.addSynthetic(id, [first]);
      }
      // The real times are now held nowhere else, so they stay until uploaded.
      if (visits.length > 0) return this.deps.store.putUnfinished(id, { ...change, uploadOnly: true });
    }
    await this.deps.store.deleteUnfinished(id);
  }

  /** Completes changes the extension was stopped in the middle of, before anything reads the pages. */
  private async finishInterrupted(removals: Map<string, number>): Promise<void> {
    for (const [id, change] of await this.unfinished()) {
      if (change.uploadOnly) continue;
      // The page was deleted since; there is nothing left to finish. A deletion from before the
      // change was noted is not that: the change may be a later visit arriving.
      if ((removals.get(change.url) ?? 0) >= change.at) {
        await this.deps.store.deleteUnfinished(id);
        continue;
      }
      try {
        await this.finish(id, change);
      } catch (err) {
        console.warn('[ubs] could not finish a history change', id, err);
        await this.deps.store.deleteUnfinished(id);
      }
    }
  }

  /** Records the remote visit times and adds the ones the browser lacks (within the window). */
  private async applyVisits(id: string, rec: HistoryRecord, cutoff: number, removedAt?: number): Promise<void> {
    // A deletion made here and not yet uploaded covers the other devices' visits too.
    const visits = removedAt === undefined ? rec.visits : rec.visits.filter((t) => t > removedAt + DELETION_SKEW_MS);
    await this.deps.store.putMirror(id, visits);
    const local = await localVisits(this.deps.history, rec.url);
    if (this.deps.canSetVisitTime) {
      const missing = visits.filter((t) => t >= cutoff && !local.includes(t));
      for (const visitTime of missing) {
        this.deps.guard.expect(rec.url);
        await this.deps.history.addUrl({ url: rec.url, title: rec.title, visitTime });
      }
    } else if (local.length === 0 && visits.some((t) => t >= cutoff)) {
      await this.finish(id, { url: rec.url, title: rec.title, visits: [], at: this.now() });
    }
  }

  async collectOutgoing(): Promise<Outgoing[]> {
    this.pending.clear();
    await this.finishInterrupted(await this.deps.store.removals(this.deps.opener));
    const cutoff = this.now() - this.windowMs;
    const out: Outgoing[] = [];
    const nothingToSend: DirtyHistoryEntry[] = [];
    const unfinished = await this.unfinished();
    for (const entry of await this.deps.store.dirty(MAX_OUTGOING, this.deps.opener)) {
      const id = this.deps.recordId(entry.url);
      const remote = (await this.deps.store.getMirror(id)) ?? [];
      const synthetic = new Set(await this.deps.store.getSynthetic(id));
      const local = (await localVisits(this.deps.history, entry.url)).filter((t) => !synthetic.has(t));

      // A deletion made here, even one followed by a new visit, ends what was known before it.
      const { removedAt } = entry;
      const known = mergeVisits(unfinished.get(id)?.visits ?? [], remote).filter(
        (t) => removedAt === undefined || t > removedAt + DELETION_SKEW_MS,
      );
      const visits = mergeVisits(local, known).filter((t) => t >= cutoff);

      const carried = await this.deps.store.getDeleted(id);
      const isNew = removedAt !== undefined && removedAt > (carried ?? 0);
      // A deletion older than the window has nothing left to remove, so it is dropped.
      const deletedAt = isNew ? removedAt : carried !== undefined && carried >= cutoff ? carried : undefined;

      if (!isNew && (visits.length === 0 || sameVisits(visits, remote))) {
        await this.deps.store.deleteUnfinished(id);
        nothingToSend.push(entry);
        continue;
      }
      const record: HistoryRecord = {
        url: entry.url,
        title: visits.length === 0 ? '' : (entry.title || entry.url).slice(0, HISTORY_TITLE_MAX),
        visits,
        ...(deletedAt !== undefined && { deletedAt }),
      };
      this.pending.set(id, { entry, visits, deletedAt });
      // A flat window from upload time. Tying it to the newest visit would let the server
      // read each page's last-visit time off the (plaintext) expiry.
      out.push({ id, data: record, ttlSecs: this.windowMs / 1000 });
    }
    await this.deps.store.clearDirty(nothingToSend);
    return out;
  }

  async forgetRemote(): Promise<void> {
    await this.deps.store.clearMirror();
    await this.deps.queueAll();
  }

  async onUploaded(records: Outgoing[]): Promise<void> {
    const done: DirtyHistoryEntry[] = [];
    for (const r of records) {
      const p = this.pending.get(r.id);
      if (!p) continue;
      if (p.visits.length > 0) await this.deps.store.putMirror(r.id, p.visits);
      else await this.deps.store.deleteMirror(r.id);
      if (p.deletedAt !== undefined) await this.deps.store.putDeleted(r.id, p.deletedAt);
      await this.deps.store.deleteUnfinished(r.id);
      done.push(p.entry);
    }
    await this.deps.store.clearDirty(done);
  }
}

async function localVisits(history: HistoryApi, url: string): Promise<number[]> {
  const visits = await history.getVisits({ url });
  return visits.map((v) => Math.round(v.visitTime ?? 0)).filter((t) => t > 0);
}

/** Union of visit times, newest first, capped. */
export function mergeVisits(a: number[], b: number[]): number[] {
  return [...new Set([...a, ...b])].sort((x, y) => y - x).slice(0, MAX_VISITS);
}

function sameVisits(a: number[], b: number[]): boolean {
  return a.length === b.length && a.every((t, i) => t === b[i]);
}

export function parseHistoryRecord(data: unknown): HistoryRecord | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Record<string, unknown>;
  if (typeof d.url !== 'string' || !isSyncableUrl(d.url)) return null;
  if (!Array.isArray(d.visits)) return null;
  const visits = mergeVisits(
    d.visits
      .filter((t): t is number => typeof t === 'number')
      .map(Math.round)
      .filter((t) => Number.isSafeInteger(t) && t > 0),
    [],
  );
  const deletedAt = typeof d.deletedAt === 'number' && Number.isFinite(d.deletedAt) && d.deletedAt > 0;
  if (visits.length === 0 && !deletedAt) return null;
  return {
    url: d.url,
    title: typeof d.title === 'string' ? d.title.slice(0, HISTORY_TITLE_MAX) : d.url.slice(0, HISTORY_TITLE_MAX),
    visits,
    ...(deletedAt && { deletedAt: d.deletedAt as number }),
  };
}

/** Records local history changes for the next sync. */
export class HistoryTracker {
  constructor(
    private readonly store: HistoryStore,
    private readonly guard: EchoGuard,
    /** A change couldn't be queued (no queue key yet, as before the first unlock after signing
     *  in); the next sync should queue all local history again. Deletions are lost meanwhile. */
    private readonly missed: () => Promise<void> = async () => undefined,
  ) {}

  async visited(item: { url?: string; title?: string }): Promise<boolean> {
    if (!item.url || !isSyncableUrl(item.url) || this.guard.consume(item.url)) return false;
    return this.mark({ url: item.url, title: item.title });
  }

  /** `allHistory` (clearing everything) stays local: wiping every device silently is too destructive. */
  async removed(removal: { allHistory: boolean; urls?: string[] }): Promise<boolean> {
    if (removal.allHistory) return false;
    const urls = (removal.urls ?? []).filter((u) => isSyncableUrl(u) && !this.guard.consume(u));
    let queued = false;
    for (const url of urls) queued = (await this.mark({ url, removed: true })) || queued;
    return queued;
  }

  private async mark(entry: DirtyHistoryEntry): Promise<boolean> {
    if (await this.store.markDirty(entry)) return true;
    await this.missed();
    return false;
  }

  /** Queues the local history of the last `windowMs` for upload, least recently visited first:
   *  uploads keep that order, so the server's newest-first order follows the visits. */
  async importExisting(
    search: (q: {
      text: string;
      startTime: number;
      maxResults: number;
    }) => Promise<Array<{ url?: string; title?: string; lastVisitTime?: number }>>,
    windowMs = HISTORY_WINDOW_MS,
    now = Date.now(),
  ): Promise<number> {
    const found = await search({ text: '', startTime: now - windowMs, maxResults: 100_000 });
    const items = found.sort((a, b) => (a.lastVisitTime ?? 0) - (b.lastVisitTime ?? 0));
    let queued = 0;
    for (const item of items) {
      if (item.url && isSyncableUrl(item.url)) {
        await this.store.markDirty({ url: item.url, title: item.title });
        queued += 1;
      }
    }
    return queued;
  }
}
