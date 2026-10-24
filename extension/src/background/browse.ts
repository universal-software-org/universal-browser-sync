// Read-only views of the account's bookmarks and history, for the options page.
//
// Decrypted data is kept only in this object's memory: never in extension storage, so it is gone
// when the background restarts. The controller clears it on lock and sign-out, so it never
// outlives the unlocked key.
import type { RecordPage } from '@/api/client';
import {
  BOOKMARKS_SCHEMA,
  type BookmarkRecord,
  ROOT_GUIDS,
  type RootGuid,
  parseBookmarkRecord,
} from '@/collections/bookmarks';
import { HISTORY_SCHEMA, parseHistoryRecord } from '@/collections/history';
import type { AccountKey } from '@/crypto';
import { type RecordApi, decryptRecords } from '@/sync/engine';

type PageCursor = NonNullable<RecordPage['next']>;

const BOOKMARK_PAGE = 1000;
export const HISTORY_PAGE = 100;

export type BookmarkView =
  | { kind: 'folder'; title: string; children: BookmarkView[] }
  | { kind: 'bookmark'; title: string; url: string }
  | { kind: 'separator' };

export interface BookmarksView {
  roots: BookmarkView[];
  loadedAt: number;
}

export interface HistoryItemView {
  url: string;
  title: string;
  lastVisit: number;
  visitCount: number;
}

export interface HistoryView {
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

interface HistoryState {
  items: HistoryItemView[];
  seen: Set<string>;
  /** Where the next page starts; null once the end is reached. */
  next: PageCursor | null;
  loadedAt: number;
}

type Api = Pick<RecordApi, 'getRecords'>;

export class BrowseCache {
  private bookmarksView: BookmarksView | undefined;
  private historyState: HistoryState | undefined;
  private bookmarksLoading: Promise<BookmarksView> | undefined;
  private historyLoading: Promise<HistoryView> | undefined;
  /** Bumped by clear(), so a load that was running then doesn't refill the cache. */
  private generation = 0;

  clear(): void {
    this.generation += 1;
    this.bookmarksView = undefined;
    this.historyState = undefined;
    this.bookmarksLoading = undefined;
    this.historyLoading = undefined;
  }

  /** Every bookmark, as a tree; fetched once and then served from memory until `refresh`. */
  bookmarks(api: Api, key: AccountKey, options: { refresh?: boolean } = {}): Promise<BookmarksView> {
    if (options.refresh) this.bookmarksView = undefined;
    if (this.bookmarksView) return Promise.resolve(this.bookmarksView);
    if (this.bookmarksLoading) return this.bookmarksLoading;
    const generation = this.generation;
    const loading = loadBookmarks(api, key).then((view) => {
      if (this.generation === generation) this.bookmarksView = view;
      return view;
    });
    this.bookmarksLoading = loading;
    const done = () => {
      if (this.bookmarksLoading === loading) this.bookmarksLoading = undefined;
    };
    loading.then(done, done);
    return loading;
  }

  /**
   * History loaded so far, newest first. The first call (or `refresh`) fetches the first page;
   * `more` fetches the next one.
   */
  history(api: Api, key: AccountKey, options: { more?: boolean; refresh?: boolean } = {}): Promise<HistoryView> {
    if (options.refresh) this.historyState = undefined;
    if (this.historyLoading) return this.historyLoading;
    const state = this.historyState;
    if (state && !(options.more && state.next)) return Promise.resolve(viewOf(state));
    const generation = this.generation;
    const loading = loadHistoryPage(api, key, state).then((next) => {
      if (this.generation === generation) this.historyState = next;
      return viewOf(next);
    });
    this.historyLoading = loading;
    const done = () => {
      if (this.historyLoading === loading) this.historyLoading = undefined;
    };
    loading.then(done, done);
    return loading;
  }
}

function viewOf(state: HistoryState): HistoryView {
  return { items: state.items, hasMore: state.next !== null, loadedAt: state.loadedAt };
}

async function loadBookmarks(api: Api, key: AccountKey): Promise<BookmarksView> {
  const keys = key.collection('bookmarks');
  const records = new Map<string, BookmarkRecord>();
  try {
    let cursor: PageCursor | null | undefined;
    do {
      const page = await api.getRecords('bookmarks', {
        since: cursor?.since ?? 0,
        after_id: cursor?.after_id,
        limit: BOOKMARK_PAGE,
      });
      for (const r of decryptRecords(keys, page.records).incoming) {
        const record = r.deleted || r.schema !== BOOKMARKS_SCHEMA ? null : parseBookmarkRecord(r.data);
        if (record) records.set(r.id, record);
        else records.delete(r.id);
      }
      cursor = page.next;
    } while (cursor);
  } finally {
    keys.free();
  }
  return { roots: bookmarkTree(records), loadedAt: Date.now() };
}

/**
 * The four roots in order, then an "Unsorted" folder for items not reachable from them. Children
 * follow their folder's `children` list, then items naming the folder as parent that it doesn't
 * list (as when syncing, see `applyOrder`). Each item appears once, which also breaks cycles.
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
    return [...listed, ...(byParent.get(guid) ?? [])].flatMap((child) => {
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
    const items = [...(previous?.items ?? [])];
    const seen = new Set(previous?.seen);
    for (const r of decryptRecords(keys, page.records).incoming) {
      const record = r.deleted || r.schema !== HISTORY_SCHEMA ? null : parseHistoryRecord(r.data);
      if (!record || record.deleted || seen.has(r.id)) continue;
      seen.add(r.id);
      items.push({
        url: record.url,
        title: record.title || record.url,
        lastVisit: record.visits[0] ?? r.modified,
        visitCount: record.visits.length,
      });
    }
    return { items, seen, next: page.next ?? null, loadedAt: previous?.loadedAt ?? Date.now() };
  } finally {
    keys.free();
  }
}
