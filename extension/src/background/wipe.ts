// "Replace all data on this device": clears the browser's own bookmarks and history so that,
// once those collections sync, only what is in the account remains.
import { browser } from 'wxt/browser';

import type { BookmarkNode, BookmarksApi } from '@/collections/bookmarks';

/** Firefox keeps tag assignments under this root; it is not a place for bookmarks. */
const TAGS_ROOT = 'tags________';

/**
 * Removes everything under the permanent folders. Folders themselves stay.
 * Skips managed (`unmodifiable`) and browser-synced (`syncing`) nodes, which this device does not own.
 * Returns how many top-level items were removed; one that cannot be removed does not stop the rest.
 */
export async function wipeBookmarks(api: Pick<BookmarksApi, 'getTree' | 'removeTree'>): Promise<number> {
  const [tree] = await api.getTree();
  const owned = (n: BookmarkNode) => !n.unmodifiable && !n.syncing;
  let removed = 0;
  for (const root of tree?.children ?? []) {
    if (root.id === TAGS_ROOT || !owned(root)) continue;
    for (const child of root.children ?? []) {
      if (!owned(child)) continue;
      try {
        await api.removeTree(child.id);
        removed += 1;
      } catch (err) {
        console.warn('[ubs] could not remove a bookmark while replacing local data', err);
      }
    }
  }
  return removed;
}

/** Mobile browsers may lack either API; there is then nothing of ours to clear. */
export async function wipeLocalData(): Promise<void> {
  if (browser.bookmarks) {
    await wipeBookmarks({
      getTree: () => browser.bookmarks.getTree() as Promise<BookmarkNode[]>,
      removeTree: (id) => browser.bookmarks.removeTree(id),
    });
  }
  if (browser.history) await browser.history.deleteAll();
}
