// Typed request/response protocol between the UI pages and the background,
// which owns all keys and network access.
import { browser } from 'wxt/browser';

import type { DeviceInfo } from '@/lib/device-meta';
import type { BookmarksView, HistoryView } from '@/background/browse';
import type { ServerCheck } from '@/background/server';
import type { TabsRecord } from '@/collections/tabs';
import type { CollectionSettings, LastSync } from '@/lib/storage';

/** Reported for a failed sign-in; the same for an unknown login and a wrong passphrase. */
export const WRONG_LOGIN = 'Wrong login or passphrase';

export interface SignedInStatus {
  state: 'locked' | 'unlocked';
  login: string;
  serverUrl: string;
  deviceName: string;
  lastSync: LastSync | null;
  /** The account key is kept across browser restarts. */
  staySignedIn: boolean;
}

export type Status = { state: 'signedOut' } | SignedInStatus;

export interface Credentials {
  serverUrl: string;
  login: string;
  passphrase: string;
  deviceName: string;
  /** Required by servers that only accept invited sign-ups. */
  invite?: string;
  /** Sign-in only: clear this browser's bookmarks and history once signed in. */
  replaceLocal?: boolean;
}

interface Protocol {
  getStatus: { req: object; res: Status };
  signup: { req: Credentials; res: { recoveryKey: string } };
  login: { req: Credentials; res: object };
  unlock: { req: { passphrase: string }; res: object };
  lock: { req: object; res: object };
  setStaySignedIn: { req: { enabled: boolean }; res: object };
  logout: { req: object; res: object };
  syncNow: { req: object; res: LastSync };
  getRemoteTabs: { req: object; res: TabsRecord[] };
  /** Other devices on the account (excluding this one). */
  getDevices: { req: object; res: DeviceInfo[] };
  /** Every device on the account, this one included (refreshed from the server). */
  listDevices: { req: object; res: DeviceInfo[] };
  /** Is the server reachable? */
  checkServer: { req: { serverUrl: string }; res: ServerCheck };
  /** Renames any device on the account (this one included). */
  renameDevice: { req: { deviceId: string; name: string }; res: object };
  /** Signs another device out of the account. */
  removeDevice: { req: { deviceId: string }; res: object };
  /** `queued`: the server could not be reached; the tab goes out when it can. */
  sendTab: { req: { deviceId: string; url: string; title: string }; res: { queued?: true } };
  getSettings: { req: object; res: CollectionSettings };
  recover: { req: Credentials & { recoveryKey: string }; res: object };
  getUsage: { req: object; res: { usedBytes: number; quotaBytes: number } };
  /** Permanently deletes the account and all its data from the server. */
  deleteAccount: { req: { confirmLogin: string; passphrase: string }; res: object };
  changePassphrase: { req: { current: string; next: string; signOutOthers: boolean }; res: object };
  /** New device: open a pairing and get the code to show. */
  pairStart: {
    req: { serverUrl: string; deviceName: string; replaceLocal?: boolean };
    res: { code: string; expires: number };
  };
  pairPoll: { req: object; res: { state: 'waiting' | 'joined' | 'done' | 'none'; sas?: string } };
  pairCancel: { req: object; res: object };
  /** Existing device: join with a code; returns the short code to compare. */
  pairJoin: { req: { code: string }; res: { sas: string; deviceName: string } };
  pairApprove: { req: object; res: object };
  setSettings: { req: { settings: CollectionSettings }; res: CollectionSettings };
  /** The account's bookmarks, kept in the background's memory until `refresh` or lock. */
  browseBookmarks: { req: { refresh?: boolean }; res: BookmarksView };
  /** History loaded so far, newest first; `more` fetches the next page. */
  browseHistory: { req: { more?: boolean; refresh?: boolean }; res: HistoryView };
}

export type MessageType = keyof Protocol;
export type Request<T extends MessageType = MessageType> = { type: T } & Protocol[T]['req'];
export type Response<T extends MessageType> = Protocol[T]['res'];
export type Handlers = { [T in MessageType]: (req: Request<T>) => Promise<Response<T>> };

type Envelope<T> = { ok: true; value: T } | { ok: false; error: string };

export async function send<T extends MessageType>(type: T, req: Protocol[T]['req']): Promise<Response<T>> {
  const reply = (await browser.runtime.sendMessage({ ...req, type })) as Envelope<Response<T>> | undefined;
  if (!reply) throw new Error('background did not respond');
  if (!reply.ok) throw new Error(reply.error);
  return reply.value;
}

/** Routes messages to `handlers`, turning thrown errors into `{ ok: false }` replies. */
export function listen(handlers: Handlers): void {
  browser.runtime.onMessage.addListener((message: unknown, sender) => {
    // Only our own pages may talk to the background.
    if (sender.id !== browser.runtime.id) return undefined;
    const req = message as Request;
    const handler = handlers[req?.type] as ((r: Request) => Promise<unknown>) | undefined;
    if (!handler) return undefined;
    return handler(req).then(
      (value) => ({ ok: true, value }),
      (err: unknown) => ({ ok: false, error: err instanceof Error ? err.message : String(err) }),
    );
  });
}
