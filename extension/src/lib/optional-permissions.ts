// History and bookmarks are optional permissions: they are requested when the
// user turns that collection on, so the install prompt only mentions tabs.
// (Development and e2e builds list them as required, since headless browsers
// cannot click a prompt; there `contains` is simply always true.)
import { browser } from 'wxt/browser';

export type OptionalPermission = 'history' | 'bookmarks';

export const OPTIONAL_PERMISSIONS: readonly OptionalPermission[] = ['history', 'bookmarks'];

/** Whether the browser currently grants `name`. */
export async function hasPermission(name: OptionalPermission): Promise<boolean> {
  try {
    return await browser.permissions.contains({ permissions: [name] });
  } catch {
    return false;
  }
}

/**
 * Whether the browser knows permission `name`, granted or not. A browser without the API behind it
 * (Firefox for Android has no history or bookmarks) rejects the name.
 */
export async function knowsPermission(name: string): Promise<boolean> {
  try {
    await browser.permissions.contains({ permissions: [name as Browser.runtime.ManifestPermission] });
    return true;
  } catch {
    return false;
  }
}

/**
 * The optional collections this browser can sync. Their APIs are absent until granted, so absence
 * alone says nothing; a permission the browser doesn't know does.
 */
export async function availableCollections(): Promise<Set<OptionalPermission>> {
  const known = await Promise.all(
    OPTIONAL_PERMISSIONS.map(async (name) => browser[name] !== undefined || (await knowsPermission(name))),
  );
  return new Set(OPTIONAL_PERMISSIONS.filter((_, i) => known[i]));
}
