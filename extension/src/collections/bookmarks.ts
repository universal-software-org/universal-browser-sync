// Bookmarks: one record per item, keyed by a random sync GUID. Items record
// their parent; folders also list their children, used only for ordering.
// The four roots have fixed GUIDs shared across browsers. Where a browser
// doesn't list one, an ordinary "stand-in" folder takes its place, so that what
// is in it keeps its parent and isn't uploaded as moved.
//
// Local changes are found by diffing the live tree against a mirror of the last
// synced remote state, not by listening to events: our own writes then need no
// echo suppression, and changes made while the extension slept are not missed.
//
// Each sync: pulled records are staged (applyIncoming), applied to the local
// tree parents-first (start of collectOutgoing), then the tree is diffed
// against the mirror to produce uploads.
//
// Conflicts: an item changed both locally and remotely keeps the local version
// (it differs from the mirror, so it is re-uploaded). Changed-vs-deleted keeps
// the change. A folder deleted remotely keeps locally changed contents by
// moving them to its parent. "Changed locally" means differing from both the
// mirror and the incoming record, so that a sync stopped partway isn't taken
// for edits; a folder's new list reaches the mirror only once it is in order.
//
// A folder's list is only its order, and can name items that are elsewhere or
// not uploaded yet (uploads arrive in batches). That alone is not re-uploaded.
//
// Chrome's Google-account folders are Google's to sync and are not read or
// written. Items moved into one are not deletions.
//
// After a full re-read (the server forgot tombstones this device never saw),
// mirrored items the server no longer has are staged as deletions, so they go
// through the same rules.
//
// After a restore that lost writes, the mirror is emptied instead: every local
// item then differs from it, so the local version of each is kept and uploaded.
//
// A first sync (no mirror: a new device, or bookmark sync switched back on)
// matches local items to the account's instead of copying them: identical items
// in the same folder first, then bookmarks with the same URL anywhere, which take
// the account's title and folder. The account's order wins, folders this empties
// are removed, and an interrupted first sync resumes as one.
import { BOOKMARK_TITLE_MAX, BOOKMARK_URL_MAX } from '@/lib/limits';
import type { BookmarkMirrorEntry, BookmarkStore } from '@/lib/bookmark-store';
import type { Collection, Incoming, Outgoing } from '@/sync/engine';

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

/** Whether a first sync matches bookmarks by URL: not at all, in a later pass, or now. */
type UrlMatch = 'off' | 'later' | 'adopt';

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

const isRoot = (guid: string): guid is RootGuid => (ROOT_GUIDS as readonly string[]).includes(guid);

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

function sameRecord(a: BookmarkRecord | undefined, b: BookmarkRecord | undefined): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/** Whether a local item's record says nothing new. A folder's list may differ from the mirrored
 *  one in entries for items that are elsewhere or not here yet: an upload arrives in batches, so
 *  a list can be ahead of or behind the items. Uploading the local list then would bring back
 *  folders that are about to be deleted, and put the other device's order over its own. */
function unchanged(record: BookmarkRecord, guid: string, mirror: Map<string, BookmarkMirrorEntry>): boolean {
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
function beforeOrdering(
  guid: string,
  record: BookmarkRecord,
  mirror: Map<string, BookmarkMirrorEntry>,
): BookmarkRecord {
  if (record.type !== 'folder') return record;
  const previous = mirror.get(guid)?.record;
  return { ...record, children: previous?.type === 'folder' ? previous.children : [] };
}

/** Whether a folder was moved or renamed, as opposed to only having other contents. */
function relocated(before: BookmarkRecord, after: BookmarkRecord): boolean {
  const title = (r: BookmarkRecord) => (r.type === 'separator' ? '' : r.title);
  return before.parentId !== after.parentId || title(before) !== title(after);
}

/** Whether the mirror already holds exactly this, so writing it again would change nothing. */
function sameEntry(a: BookmarkMirrorEntry | undefined, b: BookmarkMirrorEntry): boolean {
  return a !== undefined && !a.unrepresentable === !b.unrepresentable && sameRecord(a.record, b.record);
}

function kindOf(node: BookmarkNode): 'folder' | 'bookmark' | 'separator' {
  if (node.type) return node.type;
  return node.url === undefined ? 'folder' : 'bookmark';
}

/** Whether a local node takes part in sync at all. */
function isSyncableNode(node: BookmarkNode): boolean {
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
class LocalTree {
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

/** Unless it is everything, fewer deletions than this are applied from a full listing without question. */
const MASS_DELETION_MIN = 10;

export class BookmarksCollection implements Collection {
  readonly name = 'bookmarks';
  readonly schema = BOOKMARKS_SCHEMA;

  /** What a first sync that pulled nothing still has to upload; it ends once all of it is up. */
  private firstUpload?: Set<string>;

  constructor(private readonly deps: BookmarksDeps) {}

  private newGuid(): string {
    return (this.deps.newGuid ?? randomGuid)();
  }

  async applyIncoming(records: Incoming[]): Promise<void> {
    const staged: Array<[string, BookmarkRecord | null]> = [];
    for (const r of records) {
      if (r.schema !== BOOKMARKS_SCHEMA) continue;
      const record = r.deleted ? null : parseBookmarkRecord(r.data);
      if (r.deleted || record) staged.push([r.id, record]);
    }
    if (staged.length > 0) await this.deps.store.stage(staged);
  }

  async discardIncoming(): Promise<void> {
    await this.deps.store.clearStaged();
  }

  async reconcile(live: Set<string>, deleted: Set<string>): Promise<void> {
    const mirror = await this.deps.store.allMirror();
    // Records the listing marks as deleted are ordinary deletions, staged as they arrived. What
    // is missing from it altogether may be a server that lost or withheld records.
    const missing = [...mirror.keys()].filter((guid) => !live.has(guid) && !deleted.has(guid));
    // A listing that lacks most of what was synced is more likely that than deletions made
    // elsewhere. Deleting a person's bookmarks on that word is worse than bringing a few deleted
    // ones back, so keep them and upload them again.
    if (
      missing.length > 0 &&
      (missing.length === mirror.size || (missing.length >= MASS_DELETION_MIN && missing.length * 2 > mirror.size))
    ) {
      await this.deps.store.deleteMirrors(missing);
      return;
    }
    if (missing.length > 0) await this.deps.store.stage(missing.map((guid) => [guid, null]));
  }

  async forgetRemote(): Promise<void> {
    await this.deps.store.clearMirror();
  }

  async collectOutgoing(): Promise<Outgoing[]> {
    await this.applyStaged();
    const out = await this.diff();
    this.firstUpload = undefined;
    if (await this.deps.store.firstSync()) {
      if (out.length === 0) await this.deps.store.setFirstSync(false);
      else this.firstUpload = new Set(out.map((r) => r.id));
    }
    return out;
  }

  async onUploaded(records: Outgoing[]): Promise<void> {
    await this.deps.store.uploaded(records.map((r) => [r.id, r.data as BookmarkRecord | null]));
    if (!this.firstUpload) return;
    for (const r of records) this.firstUpload.delete(r.id);
    if (this.firstUpload.size === 0) {
      this.firstUpload = undefined;
      await this.deps.store.setFirstSync(false);
    }
  }

  private async loadTree(): Promise<LocalTree> {
    const { api, store, flavor } = this.deps;
    const tree = new LocalTree(await api.getTree(), flavor, await store.allMap());
    let merged = false;
    // A top-level folder that was hidden is listed again: what its stand-in holds moves into it.
    for (const guid of ROOT_GUIDS) {
      const standIn = tree.nodes.get(tree.map.get(guid) ?? '');
      const root = tree.roots.get(guid);
      if (!standIn || !root || standIn.id === root) continue;
      for (const c of standIn.children ?? []) await api.move(c.id, { parentId: root });
      await api.removeTree(standIn.id);
      await store.deleteMap(guid);
      merged = true;
    }
    if (merged) return this.loadTree();
    if (tree.home === undefined) {
      throw new Error(
        'This browser keeps bookmarks in your Google Account, which are left to Google to sync. ' +
          'To sync them here instead, turn off bookmark sync for that account in the browser.',
      );
    }
    return tree;
  }

  /** The record a local node would upload now. */
  private recordFor(
    tree: LocalTree,
    node: BookmarkNode,
    guid: string,
    mirror: Map<string, BookmarkMirrorEntry>,
  ): BookmarkRecord {
    if (isRoot(guid)) {
      return { type: 'folder', parentId: PLACES, title: '', children: this.childGuids(tree, node, mirror) };
    }
    const parentId = tree.guidOf.get(node.parentId ?? '') ?? 'other';
    const kind = kindOf(node);
    if (kind === 'separator') return { type: 'separator', parentId };
    const title = (node.title ?? '').slice(0, BOOKMARK_TITLE_MAX);
    if (kind === 'bookmark') return { type: 'bookmark', parentId, title, url: node.url! };
    return { type: 'folder', parentId, title, children: this.childGuids(tree, node, mirror) };
  }

  /** GUIDs of a folder's synced children, in order. Children this browser cannot hold, or
   *  has in a Google Account, are kept where the mirror had them, so they aren't dropped. */
  private childGuids(tree: LocalTree, folder: BookmarkNode, mirror: Map<string, BookmarkMirrorEntry>): string[] {
    const local = (folder.children ?? [])
      .filter(isSyncableNode)
      .map((c) => tree.guidOf.get(c.id))
      .filter((g): g is string => g !== undefined && !isRoot(g));
    const folderGuid = tree.guidOf.get(folder.id);
    const previous = folderGuid ? mirror.get(folderGuid)?.record : undefined;
    if (previous?.type !== 'folder') return local;
    const result = [...local];
    previous.children.forEach((child, i) => {
      if (!(mirror.get(child)?.unrepresentable || tree.inAccount(child)) || result.includes(child)) return;
      const before = previous.children
        .slice(0, i)
        .reverse()
        .find((g) => result.includes(g));
      result.splice(before === undefined ? 0 : result.indexOf(before) + 1, 0, child);
    });
    return result;
  }

  private async applyStaged(): Promise<void> {
    const { store } = this.deps;
    const staged = await store.allStaged();
    if (staged.size === 0) {
      // The first device on an empty account pulls nothing, but its upload is a first sync all the
      // same: stopped partway, it must resume as one, matching what other devices uploaded since.
      if (!(await store.firstSync()) && (await store.allMap()).size === 0 && (await store.allMirror()).size === 0) {
        await store.setFirstSync(true);
      }
      return;
    }
    const mirror = await store.allMirror();
    let tree = await this.loadTree();

    // A GUID that was never uploaded (the upload lost a race) is only a placeholder. Dropping it
    // lets first-sync matching adopt the node into the remote record it duplicates, instead of
    // creating a second copy beside it.
    const provisional = await store.provisional();
    for (const [guid, id] of [...tree.map]) {
      if (!provisional.has(guid) || mirror.has(guid) || staged.has(guid)) continue;
      await store.deleteMap(guid);
      tree.map.delete(guid);
      tree.guidOf.delete(id);
    }

    const restored = await this.restoreDeletedHere(tree, staged, mirror);

    // The full remote state: the mirror overlaid with what was just pulled.
    const remote = new Map<string, BookmarkRecord>([...mirror].map(([g, e]) => [g, e.record]));
    for (const [g, r] of staged) {
      if (r) remote.set(g, r);
      else remote.delete(g);
    }

    // Nothing synced and nothing mapped: a new device, or sync switched back on. A restore also
    // empties the mirror but keeps the mapping.
    const resumed = await store.firstSync();
    const firstSync = resumed || (mirror.size === 0 && tree.map.size === 0);
    if (firstSync && !resumed) await store.setFirstSync(true);

    // Decide conflicts against the mirror *before* touching anything. In a first sync there are
    // none: the account decides, including the order of the top-level folders.
    const changedLocally = new Set<string>();
    const check = (guid: string) => {
      const node = tree.node(guid);
      const incoming = staged.has(guid) ? staged.get(guid)! : (remote.get(guid) ?? null);
      if (node && this.changedHere(tree, node, guid, incoming, mirror, remote)) changedLocally.add(guid);
    };
    // Folders to put in order: those that changed, and those that items have arrived in, whose
    // own list may have come earlier.
    const folders = new Set<string>();
    for (const [guid, record] of staged) {
      if (record?.type === 'folder') folders.add(guid);
      if (record && remote.get(record.parentId)?.type === 'folder') folders.add(record.parentId);
    }
    if (!firstSync) new Set([...staged.keys(), ...folders]).forEach(check);
    this.keepMovedContents(tree, staged, mirror, changedLocally);

    const claimed = new Set<string>(tree.map.values());
    // Bookmarks matched by URL wait until identical items have all been matched, so a looser match
    // never takes a node an identical record wanted.
    const byUrl = firstSync || mirror.size === 0 ? 'later' : 'off';
    const later: string[] = [];
    const apply = async (guid: string, match: UrlMatch) => {
      const record = staged.get(guid) ?? null;
      try {
        const done = await this.applyOne(
          tree,
          guid,
          record,
          changedLocally.has(guid),
          mirror,
          provisional,
          claimed,
          match,
          remote,
          restored,
        );
        if (!done) later.push(guid);
      } catch (err) {
        // e.g. a concurrent move that would put a folder inside itself. Keep
        // the local state; recording the remote version as seen makes the
        // diff upload the local one, which settles the conflict.
        console.warn('[ubs] could not apply bookmark change', guid, err);
        if (record) await store.putMirror(guid, { record });
      }
    };
    for (const guid of applyOrder(remote, staged)) await apply(guid, byUrl);
    for (const guid of later.splice(0)) await apply(guid, 'adopt');

    // Order children as the remote folders list them, unless changed locally.
    tree = await this.loadTree();
    for (const guid of folders) {
      const record = remote.get(guid);
      const folder = tree.node(guid);
      if (record?.type !== 'folder' || changedLocally.has(guid) || !folder) continue;
      try {
        await this.reorder(
          folder.id,
          record.children.map((g) => tree.node(g)?.id),
        );
      } catch (err) {
        // Order is cosmetic; one folder the browser won't reorder must not fail the sync.
        console.warn('[ubs] could not reorder bookmark folder', guid, err);
      }
    }
    // Only now is each folder's new list true here (see `beforeOrdering`).
    const settled: Array<[string, BookmarkMirrorEntry]> = [];
    for (const [guid, record] of staged) {
      if (!record || !(isRoot(guid) || (record.type === 'folder' && tree.map.has(guid)))) continue;
      if (!sameEntry(mirror.get(guid), { record })) settled.push([guid, { record }]);
    }
    if (settled.length > 0) await store.putMirrors(settled);
    // The first sync ends once this device's own bookmarks are up too (see `collectOutgoing`): stopped
    // before that, it resumes as one, still matching them against what others uploaded meanwhile.
    if (firstSync) await this.removeEmptied(tree);
    await store.clearStaged();
  }

  /** Removes the folders that matching moved everything out of, which would otherwise be
   *  uploaded as new empty folders. */
  private async removeEmptied(tree: LocalTree): Promise<void> {
    for (const id of await this.deps.store.emptied()) {
      let node = tree.nodes.get(id);
      while (node && !tree.guidOf.has(node.id) && !node.unmodifiable && node.children?.length === 0) {
        await this.deps.api.remove(node.id);
        tree.removed(node.id);
        node = tree.nodes.get(node.parentId ?? '');
      }
    }
  }

  /** Whether an item was changed here, as opposed to being as it was last synced, as the
   *  incoming record has it, or partway between the two (a sync stopped while applying it). */
  private changedHere(
    tree: LocalTree,
    node: BookmarkNode,
    guid: string,
    after: BookmarkRecord | null,
    mirror: Map<string, BookmarkMirrorEntry>,
    remote: Map<string, BookmarkRecord>,
  ): boolean {
    // A node in a folder that was never synced was moved there, though its record names
    // the root it fell back to.
    if (!isRoot(guid) && node.parentId !== undefined && !tree.guidOf.has(node.parentId)) return true;
    const local = this.recordFor(tree, node, guid, mirror);
    const before = mirror.get(guid)?.record;
    const beforeList = before?.type === 'folder' ? new Set(before.children) : undefined;
    if (!before && !after) return true;
    const field = (r: BookmarkRecord | null | undefined, key: string) =>
      (r as unknown as Record<string, unknown> | null | undefined)?.[key];
    for (const key of ['parentId', 'title', 'url']) {
      const mine = field(local, key);
      if (mine !== field(before, key) && (!after || mine !== field(after, key))) return true;
    }
    if (local.type !== 'folder') return false;
    const children = local.children.filter((c) => tree.node(c)?.parentId === node.id);
    const belongs = (c: string) => mirror.get(c)?.record.parentId === guid || remote.get(c)?.parentId === guid;
    if (!children.every(belongs)) return true;
    if (after?.type !== 'folder') return false;
    // Order, compared over the items both versions have here, so that moves under way don't count.
    const stays = (c: string) =>
      remote.get(c)?.parentId === guid &&
      (!beforeList || (beforeList.has(c) && mirror.get(c)?.record.parentId === guid));
    const here = new Set(children);
    const shared = new Set(after.children.filter((c) => here.has(c) && stays(c)));
    const order = (list: string[]) => JSON.stringify(list.filter((c) => shared.has(c)));
    const mine = order(children);
    return mine !== order(after.children) && (before?.type !== 'folder' || mine !== order(before.children));
  }

  /** A folder deleted here but moved or renamed elsewhere is kept, so what was in it is staged
   *  to come back with it. */
  private async restoreDeletedHere(
    tree: LocalTree,
    staged: Map<string, BookmarkRecord | null>,
    mirror: Map<string, BookmarkMirrorEntry>,
  ): Promise<Set<string>> {
    const gone = (guid: string) => tree.map.has(guid) && !tree.node(guid);
    const restored = new Set<string>();
    for (const [guid, record] of staged) {
      const previous = mirror.get(guid)?.record;
      if (record?.type === 'folder' && previous?.type === 'folder' && gone(guid) && relocated(previous, record)) {
        restored.add(guid);
      }
    }
    // A Set's iterator also visits what is added while it runs, so this reaches every depth.
    for (const folder of restored) {
      for (const [guid, { record }] of mirror) {
        if (record.parentId !== folder || staged.has(guid) || !gone(guid)) continue;
        await this.deps.store.stage([[guid, record]]);
        staged.set(guid, record);
        restored.add(guid);
      }
    }
    return restored;
  }

  /** The other way round: a folder moved or renamed here but deleted elsewhere keeps its
   *  contents, whose own records did not change. */
  private keepMovedContents(
    tree: LocalTree,
    staged: Map<string, BookmarkRecord | null>,
    mirror: Map<string, BookmarkMirrorEntry>,
    changedLocally: Set<string>,
  ): void {
    const movedHere = new Set(
      [...changedLocally].filter((guid) => {
        const node = tree.node(guid);
        const previous = mirror.get(guid)?.record;
        if (staged.get(guid) !== null || !node || previous?.type !== 'folder') return false;
        const inNewFolder = node.parentId !== undefined && !tree.guidOf.has(node.parentId);
        return inNewFolder || relocated(previous, this.recordFor(tree, node, guid, mirror));
      }),
    );
    for (const [guid, record] of staged) {
      if (record !== null) continue;
      let parent = mirror.get(guid)?.record.parentId;
      const seen = new Set<string>();
      while (parent !== undefined && !seen.has(parent)) {
        if (movedHere.has(parent)) {
          changedLocally.add(guid);
          break;
        }
        seen.add(parent);
        parent = mirror.get(parent)?.record.parentId;
      }
    }
  }

  /** Returns false when the record waits for the URL-matching pass. */
  private async applyOne(
    tree: LocalTree,
    guid: string,
    record: BookmarkRecord | null,
    changedLocally: boolean,
    mirror: Map<string, BookmarkMirrorEntry>,
    provisional: Set<string>,
    claimed: Set<string>,
    byUrl: UrlMatch,
    remote: Map<string, BookmarkRecord>,
    restored: Set<string>,
  ): Promise<boolean> {
    const { api, store } = this.deps;
    // A pull from the start lists everything again, most of it as it is mirrored already.
    const remember = async (entry: BookmarkMirrorEntry) => {
      if (!sameEntry(mirror.get(guid), entry)) await store.putMirror(guid, entry);
    };
    if (isRoot(guid)) {
      if (record) await remember({ record: beforeOrdering(guid, record, mirror) });
      return true;
    }
    const node = tree.node(guid);
    if (record && !node && tree.inAccount(guid)) {
      await remember({ record });
      return true;
    }
    if (!record) {
      if (node && !changedLocally) await this.removeLocal(tree, node, mirror);
      await store.forget(guid);
      tree.map.delete(guid);
      return true;
    }

    // Deleted here and listed again exactly as it was synced (a full pull lists everything): that is
    // not a change elsewhere, so the deletion stands and is uploaded. Only a change, or the contents
    // of a folder kept for what moved into it, brings it back.
    if (!node && tree.map.has(guid) && !restored.has(guid)) {
      if (sameRecord(mirror.get(guid)?.record, record)) return true;
      // Uploaded by this device right before it was stopped (before `putMirror` ran), then deleted
      // locally: record it in the mirror so `diff()` uploads the tombstone instead of resurrecting it.
      if (provisional.has(guid) && !mirror.has(guid)) {
        await store.uploaded([[guid, record]]);
        return true;
      }
    }

    const parentId = await this.localParent(tree, record.parentId, remote);
    if (!node) {
      const local = await this.createLocal(tree, parentId, record, claimed, byUrl, remote);
      if (local === 'later') return false;
      if (local) {
        claimed.add(local.node.id);
        await store.setMap(guid, local.node.id);
        if (local.adopted) tree.adopted(local.node.id, guid);
        else tree.added(local.node, guid);
        await remember({ record: beforeOrdering(guid, record, mirror) });
      } else {
        await remember({ record, unrepresentable: true });
      }
      return true;
    }
    if (!changedLocally) {
      if (record.type === 'bookmark' && (node.title !== record.title || node.url !== record.url)) {
        await api.update(node.id, { title: record.title, url: record.url });
        Object.assign(node, { title: record.title, url: record.url });
      } else if (record.type === 'folder' && node.title !== record.title) {
        await api.update(node.id, { title: record.title });
        node.title = record.title;
      }
      if (node.parentId !== parentId) {
        await api.move(node.id, { parentId });
        tree.moved(node.id, parentId);
      }
    }
    await remember({ record: beforeOrdering(guid, record, mirror) });
    return true;
  }

  /** Native ID of the folder a record's parent GUID refers to; creates a top-level folder's
   *  stand-in on demand. Unknown parents fall back to "other". */
  private async localParent(tree: LocalTree, parentGuid: string, remote: Map<string, BookmarkRecord>): Promise<string> {
    let existing = tree.node(parentGuid);
    // A top-level folder emptied during this sync may have just been hidden.
    if (existing && isRoot(parentGuid) && tree.isNative(parentGuid) && !existing.children?.length) {
      const id = existing.id;
      if (!(await this.deps.api.getTree())[0]?.children?.some((c) => c.id === id)) {
        tree.unlisted(parentGuid);
        existing = undefined;
      }
    }
    if (existing) return existing.id;
    // Firefox always lists all four.
    if (!isRoot(parentGuid) || this.deps.flavor !== 'chrome') return tree.home;
    const title = STAND_IN_TITLES[parentGuid];
    // One left from before bookmark sync was switched off and on again.
    const unmapped = this.oldStandIn(tree, parentGuid, remote);
    const folder = unmapped ?? (await this.deps.api.create({ parentId: tree.home, title }));
    await this.deps.store.setMap(parentGuid, folder.id);
    if (unmapped) tree.adopted(folder.id, parentGuid);
    else tree.added(folder, parentGuid);
    tree.roots.set(parentGuid, folder.id);
    return folder.id;
  }

  /** An unmapped stand-in from before, told apart from a folder of yours that has the same name
   *  by what is in it. */
  private oldStandIn(tree: LocalTree, root: RootGuid, remote: Map<string, BookmarkRecord>): BookmarkNode | undefined {
    const title = STAND_IN_TITLES[root];
    const keyOf = (item: { url?: string; title: string }) => item.url ?? `folder:${item.title}`;
    const contentsOf = (folders: Array<BookmarkRecord | undefined>) =>
      new Set(
        folders
          .flatMap((f) => (f?.type === 'folder' ? f.children : []))
          .map((g) => remote.get(g))
          .flatMap((r) => (r && r.type !== 'separator' ? [keyOf(r)] : [])),
      );
    const wanted = contentsOf([remote.get(root)]);
    const homeGuid = tree.guidOf.get(tree.home);
    const yours = contentsOf(
      [...remote.values()].filter((r) => r.type === 'folder' && r.parentId === homeGuid && r.title === title),
    );
    let best: BookmarkNode | undefined;
    let bestScore = -1;
    for (const c of tree.nodes.get(tree.home)?.children ?? []) {
      if (kindOf(c) !== 'folder' || c.title !== title || tree.guidOf.has(c.id)) continue;
      const children = c.children ?? [];
      const score = children.filter((k) => wanted.has(keyOf(k))).length;
      if (children.length > 0 && score <= children.filter((k) => yours.has(keyOf(k))).length) continue;
      if (score > bestScore) [best, bestScore] = [c, score];
    }
    return best;
  }

  /** Creates a node for `record`, or adopts an unmapped one (first sync of a
   *  browser that already had the same bookmarks): an identical one in the same
   *  folder, or with `byUrl`, a bookmark with the same URL anywhere, which then
   *  takes the record's title and folder. Returns the node, undefined if this
   *  browser cannot hold it, or 'later' when a URL match waits for its pass. */
  private async createLocal(
    tree: LocalTree,
    parentId: string,
    record: BookmarkRecord,
    claimed: Set<string>,
    byUrl: UrlMatch,
    remote: Map<string, BookmarkRecord>,
  ): Promise<{ node: BookmarkNode; adopted: boolean } | 'later' | undefined> {
    const twin = tree.nodes
      .get(parentId)
      ?.children?.find(
        (c) =>
          !claimed.has(c.id) &&
          !tree.guidOf.has(c.id) &&
          kindOf(c) === record.type &&
          (record.type === 'separator' || c.title === record.title) &&
          (record.type !== 'bookmark' || c.url === record.url),
      );
    if (twin) return { node: twin, adopted: true };
    if (byUrl !== 'off' && record.type === 'folder') {
      const renamed = this.renamedTwin(tree, parentId, record, claimed, remote);
      if (renamed) {
        if (renamed.title !== record.title) {
          await this.deps.api.update(renamed.id, { title: record.title });
          renamed.title = record.title;
        }
        return { node: renamed, adopted: true };
      }
    }
    if (byUrl !== 'off' && record.type === 'bookmark') {
      const same = tree.bookmarksAt(record.url).find((n) => !claimed.has(n.id) && !tree.guidOf.has(n.id));
      if (same && byUrl === 'later') return 'later';
      if (same) {
        if (same.title !== record.title) {
          await this.deps.api.update(same.id, { title: record.title });
          same.title = record.title;
        }
        if (same.parentId !== parentId) {
          // Noted before the move, so an interruption cannot lose it.
          await this.deps.store.markEmptied(same.parentId!);
          await this.deps.api.move(same.id, { parentId });
          tree.moved(same.id, parentId);
        }
        return { node: same, adopted: true };
      }
    }
    if (record.type === 'separator') {
      if (this.deps.flavor === 'chrome') return undefined;
      return { node: await this.deps.api.create({ parentId, type: 'separator' }), adopted: false };
    }
    try {
      const node = await this.deps.api.create({
        parentId,
        title: record.title,
        ...(record.type === 'bookmark' ? { url: record.url } : {}),
      });
      return { node, adopted: false };
    } catch (err) {
      // e.g. a URL scheme this browser refuses to bookmark.
      console.warn('[ubs] cannot create bookmark here', err);
      return undefined;
    }
  }

  /** On a first sync, an unmapped folder in the same parent that holds the same bookmarks as the
   *  record's folder under another title (it was renamed on the account meanwhile). Without this
   *  the bookmarks move into a new folder and the old one stays behind, empty. Never a folder
   *  that another record in that parent matches by title, nor one that shares fewer than half
   *  of the bookmarks of the larger of the two. */
  private renamedTwin(
    tree: LocalTree,
    parentId: string,
    record: Extract<BookmarkRecord, { type: 'folder' }>,
    claimed: Set<string>,
    remote: Map<string, BookmarkRecord>,
  ): BookmarkNode | undefined {
    const urlsOf = (guids: string[]) =>
      new Set(guids.map((g) => remote.get(g)).flatMap((r) => (r?.type === 'bookmark' ? [r.url] : [])));
    const wanted = urlsOf(record.children);
    if (wanted.size === 0) return undefined;
    const parentGuid = tree.guidOf.get(parentId);
    const takenTitles = new Set<string>();
    for (const r of remote.values()) if (r.type === 'folder' && r.parentId === parentGuid) takenTitles.add(r.title);
    let best: BookmarkNode | undefined;
    let bestScore = 0;
    for (const c of tree.nodes.get(parentId)?.children ?? []) {
      if (kindOf(c) !== 'folder' || !isSyncableNode(c) || claimed.has(c.id) || tree.guidOf.has(c.id)) continue;
      if (takenTitles.has(c.title)) continue;
      const bookmarks = (c.children ?? []).filter((k) => k.url !== undefined);
      const score = bookmarks.filter((k) => wanted.has(k.url!)).length;
      // Most of the larger side must be shared: one URL in common is a coincidence, and adopting
      // on it would rename and merge a folder that has nothing to do with the account's.
      if (score * 2 < Math.max(bookmarks.length, wanted.size)) continue;
      if (score > bestScore) [best, bestScore] = [c, score];
    }
    return best;
  }

  /** Removes a node for a remote deletion, keeping descendants changed locally
   *  (or created locally) by moving them to the node's parent first. */
  private async removeLocal(
    tree: LocalTree,
    node: BookmarkNode,
    mirror: Map<string, BookmarkMirrorEntry>,
  ): Promise<void> {
    const survivors: BookmarkNode[] = [];
    const walk = (n: BookmarkNode) => {
      for (const c of n.children ?? []) {
        if (c.unmodifiable) continue;
        // What never syncs (bookmarklets, file: links) exists only here, so it is kept too.
        const guid = isSyncableNode(c) ? tree.guidOf.get(c.id) : undefined;
        if (!guid || !unchanged(this.recordFor(tree, c, guid, mirror), guid, mirror)) survivors.push(c);
        else walk(c);
      }
    };
    walk(node);
    for (const s of survivors) {
      await this.deps.api.move(s.id, { parentId: node.parentId });
      tree.moved(s.id, node.parentId!);
    }
    if (kindOf(node) === 'folder') await this.deps.api.removeTree(node.id);
    else await this.deps.api.remove(node.id);
    tree.removed(node.id);
  }

  /** Moves children into `order` (unknown entries skipped), others after. */
  private async reorder(folderId: string, order: Array<string | undefined>): Promise<void> {
    const current = (await this.deps.api.getChildren(folderId)).map((c) => c.id);
    const here = new Set(current);
    const wanted = order.filter((id): id is string => id !== undefined && here.has(id));
    for (const { id, index } of planMoves(current, wanted)) {
      await this.deps.api.move(id, { parentId: folderId, ...(index !== undefined && { index }) });
    }
  }

  /** Local items that differ from the mirror, plus deletions. */
  private async diff(): Promise<Outgoing[]> {
    const { store } = this.deps;
    const tree = await this.loadTree();
    const mirror = await store.allMirror();

    // Give new local items GUIDs first, so folders can list them.
    const added: Array<[string, string]> = [];
    const visit = (node: BookmarkNode) => {
      for (const c of node.children ?? []) {
        if (!isSyncableNode(c)) continue;
        if (!tree.guidOf.has(c.id)) {
          const guid = this.newGuid();
          added.push([guid, c.id]);
          tree.map.set(guid, c.id);
          tree.guidOf.set(c.id, guid);
        }
        visit(c);
      }
    };
    for (const id of tree.roots.values()) visit(tree.nodes.get(id)!);
    if (added.length > 0) await store.addProvisional(added);

    const out: Outgoing[] = [];
    const seen = new Set<string>();
    const emit = (node: BookmarkNode, guid: string) => {
      seen.add(guid);
      const record = this.recordFor(tree, node, guid, mirror);
      if (!unchanged(record, guid, mirror)) out.push({ id: guid, data: record });
    };
    const walk = (node: BookmarkNode) => {
      for (const c of node.children ?? []) {
        const guid = isSyncableNode(c) ? tree.guidOf.get(c.id) : undefined;
        if (!guid || isRoot(guid)) continue;
        emit(c, guid);
        walk(c);
      }
    };
    for (const [root, id] of tree.roots) {
      const node = tree.nodes.get(id)!;
      emit(node, root);
      walk(node);
    }

    // A top-level folder that was emptied and then hidden: say so, or its old list stays.
    for (const root of ROOT_GUIDS) {
      const previous = mirror.get(root)?.record;
      if (tree.roots.has(root) || previous?.type !== 'folder') continue;
      // Keep what this device never saw, and what it cannot hold.
      const children = previous.children.filter((c) => {
        const entry = mirror.get(c);
        return !entry || tree.inAccount(c) || (entry.unrepresentable && entry.record.parentId === root);
      });
      const record: BookmarkRecord = { ...previous, children };
      if (!sameRecord(record, previous)) out.push({ id: root, data: record });
    }

    // Mapped items that are gone locally were deleted here.
    for (const [guid, id] of tree.map) {
      if (seen.has(guid) || tree.nodes.has(id) || tree.inAccount(guid)) continue;
      if (isRoot(guid)) {
        // A stand-in folder was deleted; its contents produce their own deletions.
        await store.deleteMap(guid);
      } else if (mirror.has(guid)) {
        out.push({ id: guid, data: null });
      } else {
        await store.deleteMap(guid); // created and deleted between syncs
      }
    }
    return out;
  }
}

/**
 * The moves that put a folder's children (`current`) in the order of `wanted`, those it doesn't name
 * after them. An `index` is always above where the item is, which both browsers count the same way
 * (going down, Chrome counts the item itself and Firefox doesn't); without one, it goes last.
 *
 * The longest run of children already in order stays put, so one bookmark dragged to the end of a
 * folder is one move, not one for every bookmark it passed. Where moving each child up to its place
 * in turn takes no more moves, that is the plan.
 */
export function planMoves(current: string[], wanted: string[]): Array<{ id: string; index?: number }> {
  const named = new Set(wanted);
  const target = [...named, ...current.filter((id) => !named.has(id))];
  if (target.every((id, i) => current[i] === id)) return [];
  const around = movesAround(current, target, inOrder(current, target));
  const upward = movesAround(current, target, new Set());
  return around.length < upward.length ? around : upward;
}

/** Moves every child not in `staying` (whose order must be right already) to its place. */
function movesAround(current: string[], target: string[], staying: Set<string>): Array<{ id: string; index?: number }> {
  const list = [...current];
  const moves: Array<{ id: string; index?: number }> = [];
  for (let i = 0; i < target.length; i++) {
    const id = target[i]!;
    // Only children on the move can be ahead of one that stays: they go last, out of its way, and
    // come up from there when it is their turn.
    while (staying.has(id) && list[i] !== id) {
      const [ahead] = list.splice(i, 1);
      list.push(ahead!);
      moves.push({ id: ahead! });
    }
    if (list[i] === id) continue;
    list.splice(list.indexOf(id, i), 1);
    list.splice(i, 0, id);
    moves.push({ id, index: i });
  }
  return moves;
}

/** The most children that are in `target`'s order already: a longest increasing subsequence. */
function inOrder(current: string[], target: string[]): Set<string> {
  const place = new Map(target.map((id, i) => [id, i]));
  const places = current.map((id) => place.get(id)!);
  /** For each length, the index in `current` of the smallest place a run that long can end on. */
  const ends: number[] = [];
  const before: Array<number | undefined> = [];
  for (const [i, p] of places.entries()) {
    let low = 0;
    let high = ends.length;
    while (low < high) {
      const middle = (low + high) >> 1;
      if (places[ends[middle]!]! < p) low = middle + 1;
      else high = middle;
    }
    before[i] = ends[low - 1];
    ends[low] = i;
  }
  const run = new Set<string>();
  for (let i = ends.at(-1); i !== undefined; i = before[i]) run.add(current[i]!);
  return run;
}

/** Staged GUIDs ordered parents-first by walking the remote tree from the
 *  roots; anything unreachable (orphans, deletions) comes last. */
export function applyOrder(remote: Map<string, BookmarkRecord>, staged: Map<string, unknown>): string[] {
  const byParent = new Map<string, string[]>();
  for (const [g, r] of remote) {
    const siblings = byParent.get(r.parentId);
    if (siblings) siblings.push(g);
    else byParent.set(r.parentId, [g]);
  }
  const order: string[] = [];
  const visited = new Set<string>();
  const walk = (guid: string) => {
    if (visited.has(guid)) return;
    visited.add(guid);
    if (staged.has(guid)) order.push(guid);
    const record = remote.get(guid);
    // A list can be stale: only follow children that name this folder as their parent.
    if (record?.type === 'folder') record.children.filter((c) => remote.get(c)?.parentId === guid).forEach(walk);
    // Items whose parent doesn't list them still follow their parent.
    byParent.get(guid)?.forEach(walk);
  };
  ROOT_GUIDS.forEach(walk);
  for (const guid of staged.keys()) if (!visited.has(guid)) order.push(guid);
  return order;
}
