// In-memory `browser.bookmarks` with each browser's quirks:
// - Chrome: numeric IDs, roots '1' bar / '2' other / '3' mobile with folderType,
//   no separators, and moving within a parent counts `index` *before* removal.
// - Firefox: fixed root IDs (menu, toolbar, unfiled, mobile, tags), node `type`,
//   separators.
import type { BookmarkNode, BookmarksApi, Flavor } from '@/collections/bookmarks';

interface Node {
  id: string;
  parentId?: string;
  title: string;
  url?: string;
  type?: 'bookmark' | 'folder' | 'separator';
  folderType?: string;
  syncing?: boolean;
  children?: string[];
}

export const ROOTS: Record<Flavor, Record<'toolbar' | 'other' | 'mobile' | 'menu', string | undefined>> = {
  chrome: { toolbar: '1', other: '2', mobile: '3', menu: undefined },
  firefox: { toolbar: 'toolbar_____', other: 'unfiled_____', mobile: 'mobile______', menu: 'menu________' },
};

export class FakeBookmarks implements BookmarksApi {
  private readonly nodes = new Map<string, Node>();
  private nextId = 100;
  readonly rootId: string;
  /** Chromium leaves these top-level folders out of the tree, and refuses to create in them,
   *  while they are empty: the bar on Android, Mobile bookmarks on desktop. */
  readonly hiddenWhenEmpty = new Set<string>();

  constructor(readonly flavor: Flavor) {
    const folder = (id: string, parentId: string | undefined, title: string, folderType?: string) => {
      this.nodes.set(id, {
        id,
        parentId,
        title,
        children: [],
        folderType,
        ...(flavor === 'firefox' ? { type: 'folder' as const } : {}),
      });
      if (parentId) this.nodes.get(parentId)!.children!.push(id);
    };
    if (flavor === 'chrome') {
      this.rootId = '0';
      folder('0', undefined, '');
      folder('1', '0', 'Bookmarks bar', 'bookmarks-bar');
      folder('2', '0', 'Other bookmarks', 'other');
      folder('3', '0', 'Mobile bookmarks', 'mobile');
    } else {
      this.rootId = 'root________';
      folder('root________', undefined, '');
      folder('menu________', 'root________', 'Bookmarks Menu');
      folder('toolbar_____', 'root________', 'Bookmarks Toolbar');
      folder('tags________', 'root________', 'Tags');
      folder('unfiled_____', 'root________', 'Other Bookmarks');
      folder('mobile______', 'root________', 'Mobile Bookmarks');
    }
  }

  private inSync(n: Node): boolean {
    for (let p: Node | undefined = n; p; p = p.parentId ? this.nodes.get(p.parentId) : undefined) {
      if (p.syncing) return true;
    }
    return false;
  }

  private hidden(id: string): boolean {
    return this.hiddenWhenEmpty.has(id) && this.nodes.get(id)!.children!.length === 0;
  }

  private view(id: string): BookmarkNode {
    const n = this.nodes.get(id)!;
    const parent = n.parentId ? this.nodes.get(n.parentId) : undefined;
    return {
      id: n.id,
      parentId: n.parentId,
      index: parent?.children!.indexOf(n.id),
      title: n.title,
      ...(n.url !== undefined ? { url: n.url } : {}),
      ...(n.type ? { type: n.type } : {}),
      ...(n.folderType ? { folderType: n.folderType } : {}),
      ...(this.inSync(n) ? { syncing: true } : {}),
      ...(n.children ? { children: n.children.filter((c) => !this.hidden(c)).map((c) => this.view(c)) } : {}),
    };
  }

  private need(id: string): Node {
    const n = this.nodes.get(id);
    if (!n) throw new Error(`no bookmark ${id}`);
    return n;
  }

  async getTree(): Promise<BookmarkNode[]> {
    return [this.view(this.rootId)];
  }

  async getChildren(id: string): Promise<BookmarkNode[]> {
    return (this.need(id).children ?? []).map((c) => {
      const { children: _children, ...rest } = this.view(c);
      return rest;
    });
  }

  async create(d: {
    parentId: string;
    index?: number;
    title?: string;
    url?: string;
    type?: 'separator';
  }): Promise<BookmarkNode> {
    if (d.type === 'separator' && this.flavor === 'chrome') throw new Error('Chrome has no separators');
    if (this.hidden(d.parentId)) throw new Error("Can't find parent bookmark for id.");
    const parent = this.need(d.parentId);
    if (!parent.children) throw new Error('parent is not a folder');
    const id = String(this.nextId++);
    const isFolder = d.type !== 'separator' && d.url === undefined;
    const node: Node = {
      id,
      parentId: d.parentId,
      title: d.type === 'separator' ? '' : (d.title ?? ''),
      ...(d.url !== undefined ? { url: d.url } : {}),
      ...(isFolder ? { children: [] } : {}),
      ...(this.flavor === 'firefox' ? { type: d.type ?? (isFolder ? 'folder' : 'bookmark') } : {}),
    };
    this.nodes.set(id, node);
    parent.children.splice(d.index ?? parent.children.length, 0, id);
    return this.view(id);
  }

  async update(id: string, changes: { title?: string; url?: string }): Promise<unknown> {
    Object.assign(this.need(id), changes);
    return this.view(id);
  }

  async move(id: string, dest: { parentId?: string; index?: number }): Promise<unknown> {
    const node = this.need(id);
    const from = this.need(node.parentId!);
    const to = this.need(dest.parentId ?? node.parentId!);
    for (let p: Node | undefined = to; p; p = p.parentId ? this.nodes.get(p.parentId) : undefined) {
      if (p.id === id) throw new Error('cannot move a folder into itself');
    }
    const oldIndex = from.children!.indexOf(id);
    from.children!.splice(oldIndex, 1);
    let index = dest.index ?? to.children!.length;
    // Chrome's quirk: within one parent, a downward index counts the moved item.
    if (this.flavor === 'chrome' && from === to && dest.index !== undefined && dest.index > oldIndex) index -= 1;
    to.children!.splice(Math.min(index, to.children!.length), 0, id);
    node.parentId = to.id;
    return this.view(id);
  }

  async remove(id: string): Promise<void> {
    const n = this.need(id);
    if (n.children?.length) throw new Error('cannot remove a non-empty folder');
    this.detach(n);
  }

  async removeTree(id: string): Promise<void> {
    this.detach(this.need(id));
  }

  private detach(n: Node): void {
    const parent = this.nodes.get(n.parentId!)!;
    parent.children = parent.children!.filter((c) => c !== n.id);
    const drop = (x: Node) => {
      this.nodes.delete(x.id);
      x.children?.forEach((c) => drop(this.nodes.get(c)!));
    };
    drop(n);
  }

  // ---- test helpers ----

  /** Chrome signed in to a Google Account: a second set of top-level folders, synced by Google. */
  addAccountStorage(): { toolbar: string; other: string } {
    const add = (title: string, folderType: string) => {
      const id = String(this.nextId++);
      this.nodes.set(id, { id, parentId: this.rootId, title, folderType, syncing: true, children: [] });
      this.nodes.get(this.rootId)!.children!.push(id);
      return id;
    };
    return { toolbar: add('Bookmarks bar', 'bookmarks-bar'), other: add('Other bookmarks', 'other') };
  }

  /** The older kind of Chrome sync: the only top-level folders are the synced ones. */
  turnOnLegacySync(): void {
    for (const id of ['1', '2', '3']) this.nodes.get(id)!.syncing = true;
  }

  /** The person adds a bookmark in the browser's own UI, which may use a hidden folder. */
  async addByHand(parentId: string, title: string, url: string): Promise<void> {
    const wasHidden = this.hiddenWhenEmpty.delete(parentId);
    await this.create({ parentId, title, url });
    if (wasHidden) this.hiddenWhenEmpty.add(parentId);
  }

  root(name: 'toolbar' | 'other' | 'mobile' | 'menu'): string {
    const id = ROOTS[this.flavor][name];
    if (!id) throw new Error(`${this.flavor} has no ${name} root`);
    return id;
  }

  find(pred: (n: BookmarkNode) => boolean): BookmarkNode | undefined {
    const walk = (n: BookmarkNode): BookmarkNode | undefined => {
      if (pred(n)) return n;
      for (const c of n.children ?? []) {
        const hit = walk(c);
        if (hit) return hit;
      }
      return undefined;
    };
    return walk(this.view(this.rootId));
  }

  /** A browser-neutral picture of a folder: titles, URLs and separators, nested. */
  shape(folderId: string): unknown[] {
    return (this.need(folderId).children ?? []).map((id) => {
      const n = this.need(id);
      if (n.type === 'separator') return '---';
      if (n.url !== undefined) return `${n.title} <${n.url}>`;
      return { [n.title]: this.shape(id) };
    });
  }
}
