// The stored state the popup and settings pages read and watch directly. Kept apart from
// `storage.ts`, which re-exports it, so the pages don't bundle the background's IndexedDB code.
import { storage } from 'wxt/utils/storage';

import type { DeviceInfo } from './device-meta';
import type { TabsRecord } from '@/collections/tabs';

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

/** The signed-in account; null when signed out. Open pages watch it to notice a sign-out. */
export const accountItem = storage.defineItem<AccountState | null>('local:account', { fallback: null });

/** Why this device was signed out without the user doing it here. Cleared at the next sign-in. */
export interface SignOutNotice {
  /** Removed from the account on another device, or the account was deleted there. */
  reason: 'revoked';
  at: number;
}

export const signOutNoticeItem = storage.defineItem<SignOutNotice | null>('local:signOutNotice', { fallback: null });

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
