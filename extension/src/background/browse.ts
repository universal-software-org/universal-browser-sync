// Read-only views of the account's open tabs, bookmarks and history, for the popup and the
// settings page.
//
// Decrypted data is kept only in memory: never in extension storage, so it is gone when the
// background restarts. Everything is cached in `BrowseCache`, which the controller clears on lock
// and sign-out, so it never outlives the unlocked key. Requests after the
// first fetch only what changed since the last one; `refresh` starts over. When fetching fails, the last copy comes back
// with the error, so the views still show something offline.
import type { RecordPage } from '@/api/client';
import {
  BOOKMARKS_SCHEMA,
  type BookmarkRecord,
  ROOT_GUIDS,
  type RootGuid,
  parseBookmarkRecord,
} from '@/collections/bookmarks';
import { HISTORY_SCHEMA, parseHistoryRecord } from '@/collections/history';
import { TABS_SCHEMA, type TabsRecord, joinTabs } from '@/collections/tabs';
import type { AccountKey } from '@/crypto';
import { type Incoming, type RecordApi, decryptRecords } from '@/sync/engine';

type PageCursor = NonNullable<RecordPage['next']>;

const BOOKMARK_PAGE = 1000;
/** A device has a snapshot, up to 256 KiB, and up to 64 small changes. */
const TABS_PAGE = 200;
const TABS_REREAD_MS = 24 * 3600 * 1000;
export const HISTORY_PAGE = 100;

export type BookmarkView =
  | { kind: 'folder'; title: string; children: BookmarkView[] }
  | { kind: 'bookmark'; title: string; url: string }
  | { kind: 'separator' };

/** Set when fetching failed and the view is the last copy loaded (at `loadedAt`). */
interface Stale {
  error?: string;
}

export interface TabsView extends Stale {
  /** Each device's latest snapshot, most recently changed first. */
  devices: TabsRecord[];
  loadedAt: number;
}

export interface BookmarksView extends Stale {
  roots: BookmarkView[];
  loadedAt: number;
}

export interface HistoryItemView {
  url: string;
  title: string;
  lastVisit: number;
  visitCount: number;
}

export interface HistoryView extends Stale {
  /** Most recently changed first, roughly most recently visited first. */
  items: HistoryItemView[];
  hasMore: boolean;
  loadedAt: number;
}

const ROOT_LABELS: Record<RootGuid, string> = {
  toolbar: 'Bookmarks toolbar',
  other: 'Other bookmarks',
  mobile: 'Mobile bookmarks',
  menu: 'Bookmarks menu',
};
export const UNSORTED_LABEL = 'Unsorted';

/**
 * How far the cache has read a collection: every record written later has a newer `modified`
 * than the collection's last-modified time seen at the end of the last read.
 */
interface ReadMark {
  upTo: number;
  epoch: string;
}

interface TabsState {
  /** Snapshots and changes, as they came. */
  records: Map<string, unknown>;
  mark: ReadMark;
  readInFull: number;
  view: TabsView;
}

interface BookmarksState {
  records: Map<string, BookmarkRecord>;
  mark: ReadMark;
  view: BookmarksView;
}

interface HistoryEntry {
  id: string;
  item: HistoryItemView;
}

interface HistoryState {
  entries: HistoryEntry[];
  seen: Set<string>;
  /** Where the next older page starts; null once the end is reached. */
  next: PageCursor | null;
  mark: ReadMark;
  loadedAt: number;
}

type Api = Pick<RecordApi, 'getRecords'>;

/** Shares one load among callers: a call while one is running gets that load's result instead of starting another. */
class SingleFlight<V> {
  private current: Promise<V> | undefined;

  run(start: () => Promise<V>): Promise<V> {
    if (this.current) return this.current;
    const loading = start();
    this.current = loading;
    const done = () => {
      if (this.current === loading) this.current = undefined;
    };
    loading.then(done, done);
    return loading;
  }

  reset(): void {
    this.current = undefined;
  }
}

export class BrowseCache {
  private tabsState: TabsState | undefined;
  private bookmarksState: BookmarksState | undefined;
  private historyState: HistoryState | undefined;
  private readonly tabsFlight = new SingleFlight<TabsView>();
  private readonly bookmarksFlight = new SingleFlight<BookmarksView>();
  private readonly historyFlight = new SingleFlight<HistoryView>();
  /** Bumped by clear(), so a load that was running then doesn't refill the cache. */
  private generation = 0;

  clear(): void {
    this.generation += 1;
    this.tabsState = undefined;
    this.bookmarksState = undefined;
    this.historyState = undefined;
    this.tabsFlight.reset();
    this.bookmarksFlight.reset();
    this.historyFlight.reset();
  }

  /** Every device's open tabs; fetched in full once, then only what changed since. */
  tabs(api: Api, key: AccountKey): Promise<TabsView> {
    return this.tabsFlight.run(() => {
      const generation = this.generation;
      const loaded = loadTabs(api, key, this.tabsState).then((state) => {
        if (this.generation === generation) this.tabsState = state;
        return state.view;
      });
      return this.orLastCopy(loaded, generation, () => this.tabsState?.view);
    });
  }

  /** Every bookmark, as a tree; fetched in full once, then brought up to date on each call until `refresh`. */
  bookmarks(api: Api, key: AccountKey, options: { refresh?: boolean } = {}): Promise<BookmarksView> {
    return this.bookmarksFlight.run(() => {
      const generation = this.generation;
      const previous = options.refresh ? undefined : this.bookmarksState;
      const loaded = loadBookmarks(api, key, previous).then((state) => {
        if (this.generation === generation) this.bookmarksState = state;
        return state.view;
      });
      return this.orLastCopy(loaded, generation, () => this.bookmarksState?.view);
    });
  }

  /**
   * History loaded so far, newest first. The first call (or `refresh`) fetches the first page;
   * `more` fetches the next one; any other call adds what changed since.
   */
  history(api: Api, key: AccountKey, options: { more?: boolean; refresh?: boolean } = {}): Promise<HistoryView> {
    return this.historyFlight.run(() => {
      const state = options.refresh ? undefined : this.historyState;
      if (state && options.more && !state.next) return Promise.resolve(viewOf(state));
      const generation = this.generation;
      const load = !state
        ? loadHistoryPage(api, key, undefined)
        : options.more
          ? loadHistoryPage(api, key, state)
          : updateHistory(api, key, state);
      const loaded = load.then((next) => {
        if (this.generation === generation) this.historyState = next;
        return viewOf(next);
      });
      return this.orLastCopy(loaded, generation, () => this.historyState && viewOf(this.historyState));
    });
  }

  /** `loading`, or if it fails, the last copy with the error; throws only if there is none. */
  private async orLastCopy<V extends Stale>(
    loading: Promise<V>,
    generation: number,
    last: () => V | undefined,
  ): Promise<V> {
    try {
      return await loading;
    } catch (err) {
      // Not across a clear(): that copy belonged to a lock or account that is gone.
      const copy = this.generation === generation ? last() : undefined;
      if (!copy) throw err;
      return { ...copy, error: err instanceof Error ? err.message : String(err) };
    }
  }
}

function viewOf(state: HistoryState): HistoryView {
  return { items: state.entries.map((e) => e.item), hasMore: state.next !== null, loadedAt: state.loadedAt };
}

/** Whether reading on from `mark` sees every change, deletions included. */
function canReadOn(mark: ReadMark, page: RecordPage): boolean {
  return page.epoch === mark.epoch && page.tombstones_purged_until <= mark.upTo;
}

/** Every device's open tabs that haven't expired; with `previous`, what it holds brought up to date. */
export async function loadTabs(api: Api, key: AccountKey, previous?: TabsState): Promise<TabsState> {
  const now = Date.now();
  // The server drops expired records without a word to those who read them before.
  const base = previous && now - previous.readInFull < TABS_REREAD_MS ? previous : undefined;
  const { records, mark } = await readOn(api, key, 'tabs', TABS_PAGE, base, (r) =>
    r.schema === TABS_SCHEMA ? r.data : null,
  );
  const devices = joinTabs(records).sort((a, b) => b.updated - a.updated);
  return { records, mark, readInFull: base?.readInFull ?? now, view: { devices, loadedAt: now } };
}

/** Every bookmark, or with `previous`, the bookmarks it holds plus what changed since. */
async function loadBookmarks(api: Api, key: AccountKey, previous: BookmarksState | undefined): Promise<BookmarksState> {
  const { records, mark } = await readOn(api, key, 'bookmarks', BOOKMARK_PAGE, previous, (r) =>
    r.schema === BOOKMARKS_SCHEMA ? parseBookmarkRecord(r.data) : null,
  );
  return { records, mark, view: { roots: bookmarkTree(records), loadedAt: Date.now() } };
}

const MAX_BROWSE_PAGES = 1000;

/**
 * A collection's records that `parse` accepts, by ID; with `previous`, those it holds plus what
 * changed since. Starts over if changes may have been missed (a restore, or purged tombstones).
 */
async function readOn<R>(
  api: Api,
  key: AccountKey,
  collection: string,
  limit: number,
  previous: { records: Map<string, R>; mark: ReadMark } | undefined,
  parse: (record: Incoming) => R | null,
): Promise<{ records: Map<string, R>; mark: ReadMark }> {
  const keys = key.collection(collection);
  let records = new Map(previous?.records);
  let since = previous?.mark.upTo ?? 0;
  let mark: ReadMark | undefined;
  let pages = 0;
  try {
    let cursor: PageCursor | null | undefined;
    do {
      if (++pages > MAX_BROWSE_PAGES) {
        throw new Error(`${collection}: server sent more than ${MAX_BROWSE_PAGES} pages`);
      }
      const prevSince = cursor?.since ?? since;
      const prevAfterId = cursor?.after_id ?? '';
      const page = await api.getRecords(collection, {
        since: prevSince,
        after_id: cursor?.after_id,
        limit,
      });
      if (page.records.length > limit) {
        throw new Error(`${collection}: server sent more records than asked for`);
      }
      if (previous && !cursor && !canReadOn(previous.mark, page)) {
        records = new Map();
        since = 0;
        previous = undefined;
        continue;
      }
      if (
        page.next &&
        !(page.next.since > prevSince || (page.next.since === prevSince && (page.next.after_id ?? '') > prevAfterId))
      ) {
        throw new Error(`${collection}: server page cursor did not advance`);
      }
      for (const r of decryptRecords(keys, page.records).incoming) {
        const record = r.deleted ? null : parse(r);
        if (record !== null) records.set(r.id, record);
        else records.delete(r.id);
      }
      cursor = page.next;
      mark = { upTo: page.last_modified, epoch: page.epoch };
    } while (cursor || !mark);
  } finally {
    keys.free();
  }
  return { records, mark };
}

/**
 * The four roots in order, then an "Unsorted" folder for items not reachable from them. Children
 * follow their folder's `children` list where they name it as parent, then items naming it that it
 * doesn't list (as when syncing, see `applyOrder`). Each item appears once, which also breaks cycles.
 */
export function bookmarkTree(records: Map<string, BookmarkRecord>): BookmarkView[] {
  const byParent = new Map<string, string[]>();
  for (const [guid, r] of records) {
    const siblings = byParent.get(r.parentId);
    if (siblings) siblings.push(guid);
    else byParent.set(r.parentId, [guid]);
  }
  const visited = new Set<string>(ROOT_GUIDS);
  const childrenOf = (guid: string): BookmarkView[] => {
    const parent = records.get(guid);
    const listed = parent?.type === 'folder' ? parent.children : [];
    const own = listed.filter((child) => records.get(child)?.parentId === guid);
    return [...own, ...(byParent.get(guid) ?? [])].flatMap((child) => {
      const view = nodeOf(child);
      return view ? [view] : [];
    });
  };
  const nodeOf = (guid: string): BookmarkView | null => {
    const r = records.get(guid);
    if (!r || visited.has(guid)) return null;
    visited.add(guid);
    if (r.type === 'bookmark') return { kind: 'bookmark', title: r.title || r.url, url: r.url };
    if (r.type === 'separator') return { kind: 'separator' };
    return { kind: 'folder', title: r.title, children: childrenOf(guid) };
  };

  const roots: BookmarkView[] = [];
  for (const root of ROOT_GUIDS) {
    const children = childrenOf(root);
    if (children.length > 0) roots.push({ kind: 'folder', title: ROOT_LABELS[root], children });
  }
  const unsorted = [...records.keys()].flatMap((guid) => {
    const view = nodeOf(guid);
    return view && view.kind !== 'separator' ? [view] : [];
  });
  if (unsorted.length > 0) roots.push({ kind: 'folder', title: UNSORTED_LABEL, children: unsorted });
  return roots;
}

async function loadHistoryPage(api: Api, key: AccountKey, previous: HistoryState | undefined): Promise<HistoryState> {
  const keys = key.collection('history');
  try {
    const page = await api.getRecords('history', {
      since: previous?.next?.since ?? 0,
      after_id: previous?.next?.after_id,
      limit: HISTORY_PAGE,
      order: 'desc',
    });
    const entries = [...(previous?.entries ?? [])];
    const seen = new Set(previous?.seen);
    for (const r of decryptRecords(keys, page.records).incoming) {
      const record = r.deleted || r.schema !== HISTORY_SCHEMA ? null : parseHistoryRecord(r.data);
      if (!record || record.visits.length === 0 || seen.has(r.id)) continue;
      seen.add(r.id);
      entries.push({ id: r.id, item: historyItem(record, r.modified) });
    }
    return {
      entries,
      seen,
      next: page.next ?? null,
      // Older pages don't move the mark: what changed since the first page is newer than all of them.
      mark: previous?.mark ?? { upTo: page.last_modified, epoch: page.epoch },
      loadedAt: previous?.loadedAt ?? Date.now(),
    };
  } finally {
    keys.free();
  }
}

/**
 * The history already loaded with what changed since moved to the top, newest first, and what was
 * deleted removed. Starts over from the first page if changes may have been missed, or if more
 * than a page changed.
 */
async function updateHistory(api: Api, key: AccountKey, state: HistoryState): Promise<HistoryState> {
  const keys = key.collection('history');
  let page: RecordPage;
  let changes: Incoming[];
  try {
    page = await api.getRecords('history', { since: state.mark.upTo, limit: HISTORY_PAGE });
    changes = decryptRecords(keys, page.records).incoming;
  } finally {
    keys.free();
  }
  if (!canReadOn(state.mark, page) || page.next) return loadHistoryPage(api, key, undefined);
  const changed = new Set(changes.map((r) => r.id));
  const entries = state.entries.filter((e) => !changed.has(e.id));
  // Oldest change first, so each goes on top of the ones before it.
  for (const r of changes) {
    const record = r.deleted || r.schema !== HISTORY_SCHEMA ? null : parseHistoryRecord(r.data);
    if (record && record.visits.length > 0) entries.unshift({ id: r.id, item: historyItem(record, r.modified) });
  }
  return {
    entries,
    // A changed record has left its place among the older pages, so paging can't return it again.
    seen: new Set([...state.seen, ...changed]),
    next: state.next,
    mark: { upTo: page.last_modified, epoch: page.epoch },
    loadedAt: Date.now(),
  };
}

function historyItem(record: NonNullable<ReturnType<typeof parseHistoryRecord>>, modified: number): HistoryItemView {
  return {
    url: record.url,
    title: record.title || record.url,
    lastVisit: record.visits[0] ?? modified,
    visitCount: record.visits.length,
  };
}
