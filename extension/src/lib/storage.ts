// Every piece of persisted extension state, in one place.
//
// `local:` survives restarts. `session:` lives in memory until the browser
// closes, so the unlocked account key is never written to disk.
import { storage } from 'wxt/utils/storage';

import { clearUbsDb } from './db';
import { clearPersistedKey, persistedKeyItem, staySignedInItem } from './keystore';

import type { DeviceInfo } from './device-meta';
import type { TabsRecord } from '@/collections/tabs';
import type { Cursor } from '@/sync/engine';

export interface KdfParams {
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

export interface LastSync {
  at: number;
  error?: string;
  /** The server could not be reached; the last good sync time is kept in `at`. */
  offline?: true;
  /** When it first became unreachable, so a long outage can be reported as a problem. */
  offlineSince?: number;
}

export const accountItem = storage.defineItem<AccountState | null>('local:account', { fallback: null });

/** base64 account key while unlocked. */
export const accountKeyItem = storage.defineItem<string | null>('session:accountKey', { fallback: null });

export const cursorsItem = storage.defineItem<Record<string, Cursor>>('local:cursors', { fallback: {} });

export const lastSyncItem = storage.defineItem<LastSync | null>('local:lastSync', { fallback: null });

/** Other devices' open tabs, keyed by device ID. */
export const remoteTabsItem = storage.defineItem<Record<string, TabsRecord>>('local:remoteTabs', { fallback: {} });

/** JSON of the tabs snapshot last uploaded, to skip no-op uploads. */
export const lastTabsUploadItem = storage.defineItem<string | null>('local:lastTabsUpload', { fallback: null });

/** The account's devices as last fetched from the server. */
export const devicesItem = storage.defineItem<DeviceInfo[]>('local:devices', { fallback: [] });

/** IDs of commands already handled, to ignore replays. */
export const seenCommandsItem = storage.defineItem<string[]>('local:seenCommands', { fallback: [] });

/** A sealed send-tab command waiting for the network. See `sync/send-queue.ts`. */
export interface QueuedCommand {
  id: string;
  targetDevice: string;
  /** base64 of the encrypted command; the same bytes are retried, so a duplicate carries the same command ID. */
  payload: string;
  queuedAt: number;
}

export const sendQueueItem = storage.defineItem<QueuedCommand[]>('local:sendQueue', { fallback: [] });

export interface CollectionSettings {
  tabs: boolean;
  history: boolean;
  bookmarks: boolean;
}

/** Which collections sync. A preference, so it survives sign-out. */
export const collectionSettingsItem = storage.defineItem<CollectionSettings>('local:collectionSettings', {
  fallback: { tabs: true, history: true, bookmarks: true },
});

/** Whether existing local history has been queued for its first upload. */
export const historyImportedItem = storage.defineItem<boolean>('local:historyImported', { fallback: false });

/** Clears everything tied to the signed-in account. */
export async function clearAccountData(): Promise<void> {
  await storage.removeItems([
    accountItem,
    accountKeyItem,
    cursorsItem,
    lastSyncItem,
    remoteTabsItem,
    lastTabsUploadItem,
    devicesItem,
    seenCommandsItem,
    sendQueueItem,
    historyImportedItem,
    persistedKeyItem,
    staySignedInItem,
  ]);
  await clearPersistedKey();
  await clearUbsDb();
}
