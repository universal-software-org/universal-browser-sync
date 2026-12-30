// Bookmark record types, validation, comparison helpers, and the indexed local tree snapshot.
import type { BookmarkMirrorEntry, BookmarkStore } from '@/lib/bookmark-store';
import { BOOKMARK_TITLE_MAX, BOOKMARK_URL_MAX } from '@/lib/limits';

export const BOOKMARKS_SCHEMA = 1;
export const ROOT_GUIDS = ['toolbar', 'other', 'mobile', 'menu'] as const;
export type RootGuid = (typeof ROOT_GUIDS)[number];
/** Parent of the roots in records. */
export const PLACES = 'places';
/** Title of the folder that holds Firefox's Bookmarks Menu in Chrome. */
export const CHROME_MENU_FOLDER_TITLE = 'Bookmarks Menu';
/** Titles of the folders that stand in for a top-level folder this browser doesn't list: the
 *  menu in Chrome, and whichever Chromium hides while empty (the bar on Android, Mobile
 *  bookmarks on desktop). */
export const STAND_IN_TITLES: Record<RootGuid, string> = {
  toolbar: 'Bookmarks Bar',
  other: 'Other Bookmarks',
  mobile: 'Mobile Bookmarks',
  menu: CHROME_MENU_FOLDER_TITLE,
};

export type BookmarkRecord =
  | { type: 'folder'; parentId: string; title: string; children: string[] }
  | { type: 'bookmark'; parentId: string; title: string; url: string }
  | { type: 'separator'; parentId: string };

/** A node as returned by `browser.bookmarks` (the fields we use, in both browsers). */
export interface BookmarkNode {
  id: string;
  parentId?: string;
  index?: number;
  title: string;
  url?: string;
  /** Firefox only. */
  type?: 'bookmark' | 'folder' | 'separator';
  /** Chrome 134+: which permanent folder this is. */
  folderType?: string;
  /** Chrome: account-storage nodes, synced by Google rather than locally owned. */
  syncing?: boolean;
  unmodifiable?: string;
  children?: BookmarkNode[];
}

/** The parts of `browser.bookmarks` the collection uses. */
export interface BookmarksApi {
  getTree(): Promise<BookmarkNode[]>;
  getChildren(id: string): Promise<BookmarkNode[]>;
  create(details: {
    parentId: string;
    index?: number;
    title?: string;
    url?: string;
    type?: 'separator';
  }): Promise<BookmarkNode>;
  update(id: string, changes: { title?: string; url?: string }): Promise<unknown>;
  move(id: string, destination: { parentId?: string; index?: number }): Promise<unknown>;
  remove(id: string): Promise<void>;
  removeTree(id: string): Promise<void>;
}

export type Flavor = 'firefox' | 'chrome';

export interface BookmarksDeps {
  api: BookmarksApi;
  store: BookmarkStore;
  flavor: Flavor;
  newGuid?(): string;
}

/** Bookmark URLs worth syncing; others (place: queries, file:, about:) stay local.
 *  Bookmarklets (`javascript:`) never sync: one planted on a compromised
 *  device would otherwise run in the pages of every other device. */
export function isSyncableBookmarkUrl(url: string): boolean {
  return /^(https?|ftp):/i.test(url) && url.length <= BOOKMARK_URL_MAX;
}

export function randomGuid(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(9));
  return btoa(String.fromCharCode(...bytes))
    .replace(/\+/g, '-')
    .replace(/\//g, '_');
}

export const isRoot = (guid: string): guid is RootGuid => (ROOT_GUIDS as readonly string[]).includes(guid);

/** Validates a decrypted record. */
export function parseBookmarkRecord(data: unknown): BookmarkRecord | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Record<string, unknown>;
  if (typeof d.parentId !== 'string' || d.parentId.length === 0 || d.parentId.length > 64) return null;
  const title = typeof d.title === 'string' ? d.title.slice(0, BOOKMARK_TITLE_MAX) : '';
  switch (d.type) {
    case 'folder': {
      if (!Array.isArray(d.children)) return null;
      const children = [...new Set(d.children.filter((c): c is string => typeof c === 'string' && c.length <= 64))];
      return { type: 'folder', parentId: d.parentId, title, children };
    }
    case 'bookmark':
      if (typeof d.url !== 'string' || !isSyncableBookmarkUrl(d.url)) return null;
      return { type: 'bookmark', parentId: d.parentId, title, url: d.url };
    case 'separator':
      return { type: 'separator', parentId: d.parentId };
    default:
      return null;
  }
}

export function sameRecord(a: BookmarkRecord | undefined, b: BookmarkRecord | undefined): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/** Whether a local item's record says nothing new. A folder's list may differ from the mirrored
 *  one in entries for items that are elsewhere or not here yet: an upload arrives in batches, so
 *  a list can be ahead of or behind the items. Uploading the local list then would bring back
 *  folders that are about to be deleted, and put the other device's order over its own. */
export function unchanged(record: BookmarkRecord, guid: string, mirror: Map<string, BookmarkMirrorEntry>): boolean {
  const previous = mirror.get(guid)?.record;
  if (record.type !== 'folder' || previous?.type !== 'folder') return sameRecord(record, previous);
  if (relocated(previous, record)) return false;
  const stale = new Set(previous.children.filter((c) => mirror.get(c)?.record.parentId !== guid));
  const settled = (children: string[]) => JSON.stringify(children.filter((c) => !stale.has(c)));
  return settled(record.children) === settled(previous.children);
}

/** What the mirror says of an incoming record until its folder is put in order: a folder keeps
 *  the list it had, so that a sync stopped before then doesn't take the order here for a change
 *  made here. */
export function beforeOrdering(
  guid: string,
  record: BookmarkRecord,
  mirror: Map<string, BookmarkMirrorEntry>,
): BookmarkRecord {
  if (record.type !== 'folder') return record;
  const previous = mirror.get(guid)?.record;
  return { ...record, children: previous?.type === 'folder' ? previous.children : [] };
}

/** Whether a folder was moved or renamed, as opposed to only having other contents. */
export function relocated(before: BookmarkRecord, after: BookmarkRecord): boolean {
  const title = (r: BookmarkRecord) => (r.type === 'separator' ? '' : r.title);
  return before.parentId !== after.parentId || title(before) !== title(after);
}

/** Whether the mirror already holds exactly this, so writing it again would change nothing. */
export function sameEntry(a: BookmarkMirrorEntry | undefined, b: BookmarkMirrorEntry): boolean {
  return a !== undefined && !a.unrepresentable === !b.unrepresentable && sameRecord(a.record, b.record);
}

export function kindOf(node: BookmarkNode): 'folder' | 'bookmark' | 'separator' {
  if (node.type) return node.type;
  return node.url === undefined ? 'folder' : 'bookmark';
}

/** Whether a local node takes part in sync at all. */
export function isSyncableNode(node: BookmarkNode): boolean {
  const kind = kindOf(node);
  if (kind === 'bookmark') return isSyncableBookmarkUrl(node.url ?? '');
  return !node.unmodifiable;
}

/** Chrome's top-level folders for bookmarks kept in a Google Account, which Google syncs and
 *  this extension leaves alone. Under the older kind of Chrome sync the only top-level folders
 *  (IDs 1 to 3) are marked as syncing too: those are this device's bookmarks. */
function accountFolders(top: BookmarkNode[]): BookmarkNode[] {
  const folders = top.filter((n) => !n.unmodifiable);
  const local = folders.some((n) => !n.syncing);
  return folders.filter((n) => n.syncing && (local || !['1', '2', '3'].includes(n.id)));
}

/** Snapshot of the local tree with the GUID mapping applied. */
export class LocalTree {
  readonly nodes = new Map<string, BookmarkNode>();
  readonly roots = new Map<RootGuid, string>();
  readonly guidOf = new Map<string, string>();
  /** Native IDs of what is kept in a Google Account. */
  private readonly ignored = new Set<string>();
  /** See `bookmarksAt`. */
  private byUrl?: Map<string, BookmarkNode[]>;
  constructor(
    tree: BookmarkNode[],
    flavor: Flavor,
    readonly map: Map<string, string>,
  ) {
    const top = tree[0]?.children ?? [];
    const account = new Set(flavor === 'chrome' ? accountFolders(top) : []);
    const ignore = (n: BookmarkNode) => {
      this.ignored.add(n.id);
      n.children?.forEach(ignore);
    };
    const index = (n: BookmarkNode) => {
      if (account.has(n)) return ignore(n);
      this.nodes.set(n.id, n);
      n.children?.forEach(index);
    };
    tree.forEach(index);
    for (const [guid, id] of map) if (this.nodes.has(id)) this.guidOf.set(id, guid);

    if (flavor === 'firefox') {
      const ids: Record<string, RootGuid> = {
        toolbar_____: 'toolbar',
        unfiled_____: 'other',
        mobile______: 'mobile',
        menu________: 'menu',
      };
      for (const n of top) if (ids[n.id]) this.roots.set(ids[n.id]!, n.id);
    } else {
      const kinds: Record<string, RootGuid> = { 'bookmarks-bar': 'toolbar', other: 'other', mobile: 'mobile' };
      const legacy: Record<string, string> = { '1': 'bookmarks-bar', '2': 'other', '3': 'mobile' };
      for (const n of top) {
        const root = kinds[n.folderType ?? legacy[n.id] ?? ''];
        if (root && !n.unmodifiable && !account.has(n) && !this.roots.has(root)) this.roots.set(root, n.id);
      }
    }
    // A top-level folder that isn't listed lives in an ordinary folder.
    for (const guid of ROOT_GUIDS) {
      const standIn = map.get(guid);
      if (!this.roots.has(guid) && standIn && this.nodes.has(standIn)) this.roots.set(guid, standIn);
    }
    for (const [guid, id] of this.roots) this.guidOf.set(id, guid);
  }

  /** Whether a top-level folder is the browser's own rather than a stand-in. */
  isNative(guid: RootGuid): boolean {
    const id = this.roots.get(guid);
    return id !== undefined && this.map.get(guid) !== id;
  }

  /** The browser's own top-level folder that takes what has no other place. Every browser
   *  lists one, unless all it has are a Google Account's. */
  get home(): string {
    return this.roots.get((['other', 'mobile', 'toolbar'] as const).find((g) => this.isNative(g))!)!;
  }

  /** Whether an item was here but is now kept in a Google Account: neither deleted nor ours. */
  inAccount(guid: string): boolean {
    return this.ignored.has(this.map.get(guid) ?? '');
  }

  /** A top-level folder the browser stopped listing. */
  unlisted(guid: RootGuid): void {
    this.guidOf.delete(this.roots.get(guid)!);
    this.roots.delete(guid);
  }

  node(guid: string): BookmarkNode | undefined {
    const id = this.roots.get(guid as RootGuid) ?? this.map.get(guid);
    return id === undefined ? undefined : this.nodes.get(id);
  }

  /** The bookmarks with this URL when it was first asked for one, in tree order. Those added or given
   *  another URL since have GUIDs, and what this is for (first-sync matching) skips such nodes. */
  bookmarksAt(url: string): BookmarkNode[] {
    if (!this.byUrl) {
      this.byUrl = new Map();
      for (const n of this.nodes.values()) {
        if (n.url === undefined || kindOf(n) !== 'bookmark' || !isSyncableNode(n)) continue;
        const same = this.byUrl.get(n.url);
        if (same) same.push(n);
        else this.byUrl.set(n.url, [n]);
      }
    }
    return (this.byUrl.get(url) ?? []).filter((n) => this.nodes.has(n.id));
  }

  // Keep the snapshot in step with our own writes instead of re-reading the tree.

  added(node: BookmarkNode, guid: string): void {
    const n = { ...node, children: node.url === undefined && node.type !== 'separator' ? [] : undefined };
    this.nodes.set(n.id, n);
    this.nodes.get(n.parentId!)?.children?.push(n);
    this.map.set(guid, n.id);
    this.guidOf.set(n.id, guid);
  }

  /** An existing, unmapped node now stands for `guid`. */
  adopted(id: string, guid: string): void {
    this.map.set(guid, id);
    this.guidOf.set(id, guid);
  }

  moved(id: string, parentId: string): void {
    const n = this.nodes.get(id);
    if (!n) return;
    const old = this.nodes.get(n.parentId ?? '');
    if (old?.children) old.children = old.children.filter((c) => c.id !== id);
    n.parentId = parentId;
    this.nodes.get(parentId)?.children?.push(n);
  }

  removed(id: string): void {
    const n = this.nodes.get(id);
    if (!n) return;
    const parent = this.nodes.get(n.parentId ?? '');
    if (parent?.children) parent.children = parent.children.filter((c) => c.id !== id);
    const drop = (x: BookmarkNode) => {
      this.nodes.delete(x.id);
      this.guidOf.delete(x.id);
      x.children?.forEach(drop);
    };
    drop(n);
  }
}
