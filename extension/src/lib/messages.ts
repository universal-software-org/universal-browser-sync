// Typed request/response protocol between the UI pages and the background,
// which owns all keys and network access.
import { browser } from 'wxt/browser';

import type { DeviceInfo } from '@/lib/device-meta';
import type { BookmarksView, HistoryView, TabsView } from '@/background/browse';
import type { ServerCheck } from '@/background/server';
import type { CollectionSettings, LastSync } from '@/lib/storage';

/** Reported for a failed sign-in; the same for an unknown login and a wrong passphrase. */
export const WRONG_LOGIN = 'Wrong login or passphrase';

/**
 * Reported when the server refuses a sign-in for too many attempts. Someone else failing on
 * purpose can cause it too, and pairing doesn't go through the passphrase, so it still works.
 */
export const TOO_MANY_ATTEMPTS =
  'Too many sign-in attempts for this login. Try again in a minute, or pair this browser with one that is signed in.';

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
  /** Every device on the account, this one included (refreshed from the server). */
  listDevices: { req: object; res: DeviceInfo[] };
  /** Is the server reachable? */
  checkServer: { req: { serverUrl: string }; res: ServerCheck };
  /** Renames any device on the account (this one included). */
  renameDevice: { req: { deviceId: string; name: string }; res: object };
  /** Signs another device out of the account. */
  removeDevice: { req: { deviceId: string }; res: object };
  /** `queued`: the server could not be reached; the tab goes out when it can. `shareHistoryItem` follows it. */
  sendTab: { req: { deviceId: string; url: string; title: string }; res: { queued?: true } };
  getSettings: { req: object; res: CollectionSettings };
  recover: { req: Credentials & { recoveryKey: string }; res: object };
  getUsage: { req: object; res: { usedBytes: number; quotaBytes: number } };
  /** Permanently deletes the account and all its data from the server. */
  deleteAccount: { req: { confirmLogin: string; passphrase: string }; res: object };
  changePassphrase: { req: { current: string; next: string; signOutOthers: boolean }; res: object };
  /** Signed-in device: offer the account to a new device; show `code` and a QR of `link`. */
  offerStart: { req: object; res: { code: string; link: string; expires: number } };
  /** `gone`: the offer expired or was withdrawn. */
  offerPoll: { req: object; res: { state: 'waiting' | 'gone' | 'none' } | { state: 'joined'; deviceName: string } };
  /** Checks the number the new device shows and, if right, adds it. */
  offerConfirm: {
    req: { sas: string };
    res: { state: 'added'; deviceName: string } | { state: 'wrong'; left: number } | { state: 'cancelled' };
  };
  offerCancel: { req: object; res: object };
  /** New device: join the offer behind a code. Returns who is offering. */
  joinStart: {
    req: { serverUrl: string; code: string; deviceName: string; replaceLocal?: boolean };
    res: { login: string; deviceName: string };
  };
  /** New device: the user confirmed the account. The number to type on the other device comes with `joinPoll`. */
  joinAccept: { req: object; res: object };
  /** `gone`: the other device withdrew the offer, or it expired. */
  joinPoll: { req: object; res: { state: 'waiting' | 'done' | 'gone' | 'none'; sas?: string } };
  joinCancel: { req: object; res: object };
  setSettings: { req: { settings: CollectionSettings }; res: CollectionSettings };
  /** Lets the account's other devices send files here, or stops them. Ask for `downloads` first. */
  setReceiveFiles: { req: { enabled: boolean }; res: object };
  /**
   * Sends files a page put in the outbox (`lib/file-store.ts`) to a device that accepts them.
   * Answers at once; `shareHistoryItem` follows the uploads. Sending an ID again retries it.
   */
  sendFiles: { req: { deviceId: string; fileIds: string[] }; res: object };
  /** Forgets what was sent and received, except what is still moving or waiting to be saved. */
  clearShareHistory: { req: object; res: object };
  /** The user saved a received file from the page (Android): tells its sender. */
  fileSaved: { req: { id: string }; res: object };
  /** Forgets a received file waiting to be saved, unsaved. */
  discardReceivedFile: { req: { id: string }; res: object };
  /** Stops sending a file, or deletes one sent but not yet received from the server. */
  cancelFileSend: { req: { id: string }; res: object };
  /** Other devices' open tabs, fetched fresh each time. Any of these views may come back stale, with `error`. */
  browseTabs: { req: object; res: TabsView };
  /** The account's bookmarks, kept in the background's memory; each call fetches only what changed. */
  browseBookmarks: { req: { refresh?: boolean }; res: BookmarksView };
  /** History loaded so far, newest first; `more` fetches the next page, any other call what changed. */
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

// ---------------------------------------------------------------- handing files over

/**
 * A page sending files hands them to the background over a port, since a `File` can't travel in
 * a message and the page may close at any moment. It announces them, so the history lists them at
 * once; copies them into the outbox (`addToOutbox`) under the announced IDs; then closes the port.
 * However the port closes, the background then sends the files that reached the outbox and marks
 * the others failed, so no send is lost without a word.
 */
const HANDOVER_PORT = 'file-handover';

export interface AnnouncedFiles {
  deviceId: string;
  files: { id: string; name: string; size: number; type: string }[];
}

type HandoverReply = { ok: true } | { ok: false; error: string };

/** The page's side: announces `files` to `deviceId`, runs `copy`, and closes the port. */
export async function handOverFiles(announced: AnnouncedFiles, copy: () => Promise<unknown>): Promise<void> {
  const port = browser.runtime.connect({ name: HANDOVER_PORT });
  try {
    const reply = await new Promise<HandoverReply>((resolve, reject) => {
      port.onMessage.addListener((message) => resolve(message as HandoverReply));
      port.onDisconnect.addListener(() => reject(new Error('background did not respond')));
      port.postMessage(announced);
    });
    if (!reply.ok) throw new Error(reply.error);
    await copy();
  } finally {
    port.disconnect();
  }
}

/** The background's side: `announce` checks and lists the files; `handOver` runs once the port closes. */
export function listenForHandovers(handler: {
  announce(announced: AnnouncedFiles): Promise<void>;
  handOver(ids: string[]): Promise<void>;
}): void {
  browser.runtime.onConnect.addListener((port) => {
    if (port.name !== HANDOVER_PORT || port.sender?.id !== browser.runtime.id) return;
    // The IDs announced, once they are listed; the port may close before that.
    let announced: Promise<string[]> = Promise.resolve([]);
    const reply = (message: HandoverReply) => {
      try {
        port.postMessage(message);
      } catch {
        // The page closed meanwhile.
      }
    };
    port.onMessage.addListener((message) => {
      const req = message as AnnouncedFiles;
      announced = handler.announce(req).then(
        () => {
          reply({ ok: true });
          return req.files.map((f) => f.id);
        },
        (err: unknown) => {
          reply({ ok: false, error: err instanceof Error ? err.message : String(err) });
          return [];
        },
      );
    });
    port.onDisconnect.addListener(() => {
      void announced
        .then((ids) => handler.handOver(ids))
        .catch((err: unknown) => console.warn('[ubs] handing files over failed', err));
    });
  });
}
