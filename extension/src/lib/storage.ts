// Every piece of persisted extension state, in one place (the part the pages watch lives in
// `page-state.ts` and is re-exported here).
//
// `local:` survives restarts. `session:` lives in memory until the browser
// closes, so the unlocked account key is never written to disk.
import { storage } from 'wxt/utils/storage';

import { clearUbsDb } from './db';
import { historyQueueKeyItem } from './history-queue-key';
import { clearPersistedKey, persistedKeyItem, staySignedInItem } from './keystore';
import { type AccountLimits, accountItem, accountLimitsItem, devicesItem, lastSyncItem } from './page-state';

import type { Cursor } from '@/sync/engine';

export {
  type AccountLimits,
  type AccountState,
  type KdfParams,
  type LastSync,
  type SignOutNotice,
  accountItem,
  accountLimitsItem,
  devicesItem,
  lastSyncItem,
  signOutNoticeItem,
} from './page-state';

/** base64 account key while unlocked. */
export const accountKeyItem = storage.defineItem<string | null>('session:accountKey', { fallback: null });

export const cursorsItem = storage.defineItem<Record<string, Cursor>>('local:cursors', { fallback: {} });

/** SHA-256 of the tabs snapshot last uploaded, to skip no-op uploads; null when none is on the server. */
export const lastTabsUploadItem = storage.defineItem<string | null>('local:lastTabsUpload', { fallback: null });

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

/** How far back (ms) local history was last queued for upload; 0 until it has been. A longer
 *  sync window queues it again, so the older history goes up too. */
export const historyImportedItem = storage.defineItem<number>('local:historyImported', { fallback: 0 });

/** Keeps the limits from a `GET /accounts/usage` answer. */
export async function saveAccountLimits(usage: {
  denied_collections: string[];
  retention_days: number;
}): Promise<AccountLimits> {
  const limits = {
    deniedCollections: usage.denied_collections,
    retentionDays: usage.retention_days,
    fetchedAt: Date.now(),
  };
  await accountLimitsItem.setValue(limits);
  return limits;
}

/** Clears everything tied to the signed-in account. */
export async function clearAccountData(): Promise<void> {
  await storage.removeItems([
    accountItem,
    accountKeyItem,
    cursorsItem,
    lastSyncItem,
    lastTabsUploadItem,
    devicesItem,
    seenCommandsItem,
    sendQueueItem,
    historyImportedItem,
    accountLimitsItem,
    historyQueueKeyItem,
    persistedKeyItem,
    staySignedInItem,
  ]);
  await clearPersistedKey();
  await clearUbsDb();
}
