// The stored state the popup and settings pages read and watch directly. Kept apart from
// `storage.ts`, which re-exports it, so the pages don't bundle the background's IndexedDB code.
import { storage } from 'wxt/utils/storage';

import type { DeviceInfo } from './device-meta';

export interface KdfParams {
  /** Which KDF, such as `argon2id`. */
  alg: string;
  m_cost: number;
  t_cost: number;
  p_cost: number;
}

/** A signed-in device. Holds no plaintext key material. */
export interface AccountState {
  serverUrl: string;
  login: string;
  accountId: string;
  deviceId: string;
  deviceName: string;
  deviceToken: string;
  /** base64; with the passphrase, unlocks offline. */
  salt: string;
  kdf: KdfParams;
  /** base64 account key wrapped by the passphrase KEK. */
  wrappedAk: string;
}

/** The signed-in account; null when signed out. Open pages watch it to notice a sign-out. */
export const accountItem = storage.defineItem<AccountState | null>('local:account', { fallback: null });

/** Why this device was signed out without the user doing it here. Cleared at the next sign-in. */
export interface SignOutNotice {
  /** Removed from the account on another device, or the account was deleted there. */
  reason: 'revoked';
  at: number;
}

export const signOutNoticeItem = storage.defineItem<SignOutNotice | null>('local:signOutNotice', { fallback: null });

export interface AccountLimits {
  /** Collections the server won't let this account grow. */
  deniedCollections: string[];
  /** The longest the server keeps a record, in days. */
  retentionDays: number;
  /** The largest file a device may send; 0 when this account can't send files. */
  maxFileBytes: number;
  /** When they were fetched (ms); 0 to fetch them on the next sync. */
  fetchedAt: number;
}

/** The account's limits, as the server last gave them. */
export const accountLimitsItem = storage.defineItem<AccountLimits>('local:accountLimits', {
  fallback: { deniedCollections: [], retentionDays: 90, maxFileBytes: 0, fetchedAt: 0 },
});

export interface LastSync {
  at: number;
  error?: string;
  /** The server could not be reached; the last good sync time is kept in `at`. */
  offline?: true;
  /** When it first became unreachable, so a long outage can be reported as a problem. */
  offlineSince?: number;
}

export const lastSyncItem = storage.defineItem<LastSync | null>('local:lastSync', { fallback: null });

/** The account's devices as last fetched from the server. */
export const devicesItem = storage.defineItem<DeviceInfo[]>('local:devices', { fallback: [] });

/** This device lets the account's other devices send it files, saved straight to Downloads. */
export const receiveFilesItem = storage.defineItem<boolean>('local:receiveFiles', { fallback: false });

/**
 * Where a tab or file sent from or to this device has got to. Sent: `queued` (offline) or
 * `waiting`, `sending`, then `sent` or `failed`; a receipt from the other device moves it on to
 * `opened`, `received`, `saved`, `refused` or `unsaved` (it couldn't save it). A file can be
 * `cancelled` until then, which deletes it from the server. Received: tabs are
 * `opened`; files `saved`, `received` (waiting in the inbox for the user to save, on Android),
 * `refused` (receiving was off) or `unsaved`.
 */
export type ShareStatus =
  | 'queued'
  | 'waiting'
  | 'sending'
  | 'sent'
  | 'failed'
  | 'cancelled'
  | 'opened'
  | 'received'
  | 'saved'
  | 'refused'
  | 'unsaved';

/** A tab or file sent from or to this device. */
export interface ShareEntry {
  /** A sent file's outbox ID (see `lib/file-store.ts`), otherwise the command's ID. */
  id: string;
  /** The command's ID, which receipts refer to; a file has one once uploaded. */
  commandId?: string;
  /** A sent file's blob on the server, once uploaded, so it can be cancelled. */
  blobId?: string;
  direction: 'sent' | 'received';
  kind: 'tab' | 'file';
  /** The tab's title, or the file's name. */
  title: string;
  url?: string;
  size?: number;
  mime?: string;
  /** A received file still in the inbox, to be saved from a page: its chunk count. */
  chunks?: number;
  /** A received file saved by the extension. */
  downloadId?: number;
  /** The other device. */
  deviceId: string;
  deviceName: string;
  /** When it was sent or received (ms). */
  at: number;
  status: ShareStatus;
  /** When the status last changed (ms). */
  changed: number;
  /** Plaintext bytes uploaded so far, while sending a file. */
  sentBytes?: number;
  /** A sent file no longer kept to send, so Retry can't: it has to be chosen again. */
  noFile?: boolean;
  /** A sent file queued to carry on by itself: how many tries it has had. */
  tries?: number;
  error?: string;
}

/** Sent files the other device hasn't got yet: cancelling deletes them from the server. */
export const CANCELLABLE_STATUSES: readonly ShareStatus[] = ['queued', 'waiting', 'sending', 'failed', 'sent'];

/** Which actions a row of the share history offers (the UI shows the buttons, the background checks the same). */
export const canRetry = (e: ShareEntry): boolean =>
  e.direction === 'sent' && e.kind === 'file' && e.status === 'failed' && !e.noFile;
export const canCancel = (e: ShareEntry): boolean =>
  e.direction === 'sent' && e.kind === 'file' && CANCELLABLE_STATUSES.includes(e.status) && !e.noFile;
export const canDiscard = (e: ShareEntry): boolean =>
  e.direction === 'received' && e.chunks !== undefined && e.status === 'received';

/**
 * Newest first. In session storage, so the list lasts until the browser closes and never reaches
 * the disk. Written only by the background (`sync/share-history.ts`).
 */
export const shareHistoryItem = storage.defineItem<ShareEntry[]>('session:shareHistory', { fallback: [] });

/**
 * The entries of received files waiting in the inbox to be saved (Android), kept on disk like the
 * files themselves, so a browser restart doesn't lose a file before it is saved.
 */
export const waitingFilesItem = storage.defineItem<ShareEntry[]>('local:waitingFiles', { fallback: [] });
