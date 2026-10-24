// Every piece of persisted extension state, in one place (the part the pages watch lives in
// `page-state.ts` and is re-exported here).
//
// `local:` survives restarts. `session:` lives in memory until the browser
// closes, so the unlocked account key is never written to disk.
import { storage } from 'wxt/utils/storage';

import { clearUbsDb } from './db';
import { historyQueueKeyItem } from './history-queue-key';
import { clearPersistedKey, persistedKeyItem, staySignedInItem } from './keystore';
import { accountItem, devicesItem, lastSyncItem } from './page-state';

import type { Cursor } from '@/sync/engine';

export {
  type AccountState,
  type KdfParams,
  type LastSync,
  type SignOutNotice,
  accountItem,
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

/** Whether existing local history has been queued for its first upload. */
export const historyImportedItem = storage.defineItem<boolean>('local:historyImported', { fallback: false });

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
    historyQueueKeyItem,
    persistedKeyItem,
    staySignedInItem,
  ]);
  await clearPersistedKey();
  await clearUbsDb();
}
