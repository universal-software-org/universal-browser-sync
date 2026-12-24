// Persisted extension state the background owns. The part the pages watch (account, devices, limits, last sync, share history) lives in
// `page-state.ts`; import those from there.
//
// `local:` survives restarts. `session:` lives in memory until the browser
// closes, so the unlocked account key is never written to disk.
import { storage } from 'wxt/utils/storage';

import type { KeepaliveState } from '@/background/keepalive';
import { clearUbsDb } from './db';
import { historyQueueKeyItem } from './history-queue-key';
import { clearPersistedKey, persistedKeyItem, staySignedInItem } from './keystore';
import { clearFileStore } from './file-store';
import {
  type AccountLimits,
  accountItem,
  accountLimitsItem,
  devicesItem,
  identityTagItem,
  lastSyncItem,
  receiveFilesItem,
  shareHistoryItem,
  updateNoticeItem,
  waitingFilesItem,
} from './page-state';

import type { TabsChain } from '@/collections/tabs';
import type { Cursor } from '@/sync/engine';

/** base64 account key while unlocked. */
export const accountKeyItem = storage.defineItem<string | null>('session:accountKey', { fallback: null });

export const cursorsItem = storage.defineItem<Record<string, Cursor>>('local:cursors', { fallback: {} });

/** SHA-256 of the tabs snapshot last uploaded, to skip no-op uploads; null when none is on the server. */
export const lastTabsUploadItem = storage.defineItem<string | null>('local:lastTabsUpload', { fallback: null });

/** What the server holds of this device's tabs, kept in memory while the browser runs. See `collections/tabs.ts`. */
export const tabsChainItem = storage.defineItem<TabsChain | null>('session:tabsChain', { fallback: null });

export const tabsChangeRecordsItem = storage.defineItem<number>('local:tabsChangeRecords', { fallback: 0 });

/** When the last full sync started, kept while the browser runs: its background may stop and start again. */
export const lastFullSyncItem = storage.defineItem<number>('session:lastFullSync', { fallback: 0 });

/** What the push channel learned about how long it may stay quiet here. */
export const keepaliveItem = storage.defineItem<KeepaliveState>('local:keepalive', { fallback: { step: 0 } });

/** Last server epoch seen via `/v1/state`, used to detect backup restores for publish-only tabs. */
export const tabsEpochItem = storage.defineItem<string | null>('local:tabsEpoch', { fallback: null });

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

/** A file sent to this device, waiting to be saved. See `sync/files.ts`. */
export interface PendingFile {
  /** base64 of the sealed command, so no file key sits on disk readable. */
  payload: string;
  receivedAt: number;
  /** Failed tries so far; a file that keeps failing is dropped. */
  attempts: number;
}

export const pendingFilesItem = storage.defineItem<PendingFile[]>('local:pendingFiles', { fallback: [] });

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
  max_file_bytes: number;
}): Promise<AccountLimits> {
  const limits = {
    deniedCollections: usage.denied_collections,
    retentionDays: usage.retention_days,
    maxFileBytes: usage.max_file_bytes,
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
    tabsChainItem,
    tabsChangeRecordsItem,
    tabsEpochItem,
    lastFullSyncItem,
    devicesItem,
    identityTagItem,
    seenCommandsItem,
    sendQueueItem,
    historyImportedItem,
    accountLimitsItem,
    historyQueueKeyItem,
    persistedKeyItem,
    staySignedInItem,
    receiveFilesItem,
    shareHistoryItem,
    waitingFilesItem,
    pendingFilesItem,
    updateNoticeItem,
  ]);
  await clearPersistedKey();
  await clearUbsDb();
  await clearFileStore();
}
