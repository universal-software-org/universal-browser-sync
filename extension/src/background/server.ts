// Is the sync server reachable? Backs the check mark next to the server address.
import { browser } from 'wxt/browser';

import { normalizeServerUrl } from './account';

export interface ServerCheck {
  state: 'ok' | 'error' | 'needsAccess';
  message: string;
}

const CHECK_TIMEOUT_MS = 8_000;

/** GET /healthz, telling "unreachable", "blocked" and "not our server" apart. */
export async function probeServer(origin: string, fetchImpl: typeof fetch = fetch): Promise<ServerCheck> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), CHECK_TIMEOUT_MS);
  try {
    const resp = await fetchImpl(`${origin}/healthz`, {
      cache: 'no-store',
      redirect: 'manual',
      signal: controller.signal,
    });
    if (resp.type === 'opaqueredirect' || (resp.status >= 300 && resp.status < 400)) {
      return {
        state: 'error',
        message: 'Redirected to a sign-in page, so this is probably not the sync server itself.',
      };
    }
    if (resp.status === 401 || resp.status === 403) {
      return {
        state: 'error',
        message: `Refused (HTTP ${resp.status}). Something in front of the server is blocking access.`,
      };
    }
    if (!resp.ok) return { state: 'error', message: `The server answered HTTP ${resp.status}.` };
    if ((await resp.text()).trim() !== 'ok')
      return { state: 'error', message: 'Reached a web server, but it is not a sync server.' };
    return { state: 'ok', message: 'Server reachable.' };
  } catch (err) {
    const timedOut = err instanceof DOMException && err.name === 'AbortError';
    return { state: 'error', message: timedOut ? 'The server did not answer in time.' : 'Cannot reach the server.' };
  } finally {
    clearTimeout(timer);
  }
}

/** Checks `serverUrl`. Needs the browser's permission for the origin first. */
export async function checkServer(serverUrl: string): Promise<ServerCheck> {
  let origin: string;
  try {
    origin = normalizeServerUrl(serverUrl);
  } catch (err) {
    return { state: 'error', message: err instanceof Error ? err.message : 'Not a valid address.' };
  }
  const url = new URL(origin);
  if (!(await browser.permissions.contains({ origins: [`${url.protocol}//${url.hostname}/*`] }))) {
    return { state: 'needsAccess', message: 'Press Check to allow access to this server and test it.' };
  }
  return probeServer(origin);
}
