// Is the sync server reachable? Backs the check mark next to the server address.
import { browser } from 'wxt/browser';

import { MIN_SERVER_VERSION, SUPPORTED_API, readCapped } from '@/api/client';
import { compareVersions, parseVersion } from '@/lib/version';

import { normalizeServerUrl } from './account';

export type Registration = 'open' | 'invite' | 'closed';

export interface ServerCheck {
  state: 'ok' | 'error' | 'needsAccess';
  message: string;
  /** How sign-up works there, if the server says. */
  registration?: Registration;
}

const CHECK_TIMEOUT_MS = 8_000;
const MAX_PROBE_BYTES = 64 * 1024;

async function readProbeText(resp: Response): Promise<string> {
  if (!resp.body) return (await resp.text()).slice(0, MAX_PROBE_BYTES);
  return new TextDecoder().decode(await readCapped(resp, MAX_PROBE_BYTES));
}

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
    if ((await readProbeText(resp)).trim() !== 'ok')
      return { state: 'error', message: 'Reached a web server, but it is not a sync server.' };
    const info = await readInfo(origin, fetchImpl, controller.signal);
    return info.mismatch ?? { state: 'ok', message: 'Server reachable.', registration: info.registration };
  } catch (err) {
    const timedOut = err instanceof DOMException && err.name === 'AbortError';
    return { state: 'error', message: timedOut ? 'The server did not answer in time.' : 'Cannot reach the server.' };
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Reads `/v1/info`: compares the server's protocol generation with ours, and
 * picks up how sign-up works. Every sync server answers it, so one that
 * doesn't, or answers something unreadable, isn't one this extension can use.
 * A failed request throws, for `probeServer` to report.
 */
async function readInfo(
  origin: string,
  fetchImpl: typeof fetch,
  signal: AbortSignal,
): Promise<{ mismatch: ServerCheck | null; registration?: Registration }> {
  const unknown = {
    state: 'error',
    message: 'The server did not say which version it runs. Update the server.',
  } as const;
  const resp = await fetchImpl(`${origin}/v1/info`, { cache: 'no-store', redirect: 'manual', signal });
  if (!resp.ok) return { mismatch: unknown };
  let info: { api?: unknown; server?: unknown; registration?: unknown };
  try {
    info = JSON.parse(await readProbeText(resp)) as typeof info;
  } catch {
    return { mismatch: unknown };
  }
  if (typeof info.api !== 'number') return { mismatch: unknown };
  if (info.api > SUPPORTED_API) {
    return {
      mismatch: { state: 'error', message: 'This server is newer than this extension. Update the extension.' },
    };
  }
  const version = parseVersion(String(info.server));
  const tooOld = version !== null && compareVersions(version, parseVersion(MIN_SERVER_VERSION)!) < 0;
  if (info.api < SUPPORTED_API || tooOld) {
    return { mismatch: { state: 'error', message: 'This server is older than this extension. Update the server.' } };
  }
  const registration = ['open', 'invite', 'closed'].includes(info.registration as string)
    ? (info.registration as Registration)
    : undefined;
  return { mismatch: null, registration };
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
