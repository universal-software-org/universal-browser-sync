import { browser } from 'wxt/browser';

import type { OptionalPermission } from '@/lib/optional-permissions';
import { normalizeServerUrl } from '@/lib/server-url';

export const DEFAULT_SERVER = import.meta.env.DEV ? 'http://localhost:8080' : '';

/**
 * Asks for access to the server's origin, plus `permissions` (history and bookmarks, which
 * replacing local data clears). Needs the click that submitted the form: call it before awaiting
 * anything.
 */
export async function requestServerAccess(
  serverUrl: string,
  permissions: readonly OptionalPermission[] = [],
): Promise<true> {
  const url = new URL(normalizeServerUrl(serverUrl));
  // Match patterns ignore the port.
  const origins = [`${url.protocol}//${url.hostname}/*`];
  // No `contains` check first: awaiting anything before `request` makes Firefox
  // drop the user gesture. `request` resolves true at once if already granted.
  if (!(await browser.permissions.request({ origins, permissions: [...permissions] }))) {
    throw new Error(`Permission to contact ${url.host} was denied`);
  }
  return true;
}

/**
 * [`requestServerAccess`] started from a click handler, for a form that awaits other things first (its checks) and only then the
 * result: the rejection is marked handled so it is not reported as unhandled while those run, and still throws where it is awaited.
 */
export function startServerAccess(serverUrl: string, permissions: readonly OptionalPermission[] = []): Promise<true> {
  const access = requestServerAccess(serverUrl, permissions);
  access.catch(() => undefined);
  return access;
}

/** The host of `serverUrl`, or '' while it isn't a URL yet. */
export function hostOf(serverUrl: string): string {
  try {
    return new URL(serverUrl).host;
  } catch {
    return '';
  }
}
