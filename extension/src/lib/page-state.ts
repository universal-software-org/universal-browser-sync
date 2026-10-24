// The stored state the popup and settings pages read and watch directly. Kept apart from
// `storage.ts`, which re-exports it, so the pages don't bundle the background's IndexedDB code.
import { storage } from 'wxt/utils/storage';

import type { DeviceInfo } from './device-meta';
import type { TabsRecord } from '@/collections/tabs';

export interface LastSync {
  at: number;
  error?: string;
  /** The server could not be reached; the last good sync time is kept in `at`. */
  offline?: true;
  /** When it first became unreachable, so a long outage can be reported as a problem. */
  offlineSince?: number;
}

export const lastSyncItem = storage.defineItem<LastSync | null>('local:lastSync', { fallback: null });

/** Other devices' open tabs, keyed by device ID. */
export const remoteTabsItem = storage.defineItem<Record<string, TabsRecord>>('local:remoteTabs', { fallback: {} });

/** The account's devices as last fetched from the server. */
export const devicesItem = storage.defineItem<DeviceInfo[]>('local:devices', { fallback: [] });
