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
 * The optional collections this browser can sync. Their APIs are absent until granted, so absence
 * alone says nothing on desktop; mobile browsers (Firefox for Android) have neither API at all.
 */
export async function availableCollections(): Promise<Set<OptionalPermission>> {
  const present = OPTIONAL_PERMISSIONS.filter((name) => browser[name] !== undefined);
  let android = false;
  try {
    android = (await browser.runtime.getPlatformInfo()).os === 'android';
  } catch {
    // Unknown platform: offer everything, as on desktop.
  }
  return new Set(android ? present : OPTIONAL_PERMISSIONS);
}
