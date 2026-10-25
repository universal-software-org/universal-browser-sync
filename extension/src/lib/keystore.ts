// Optional "stay signed in": keeps the account key across browser restarts.
//
// The key is sealed with AES-GCM under a non-extractable WebCrypto key that
// lives in IndexedDB; the sealed bytes go in storage.local. That keeps it from
// being exported through the JavaScript API, but it is not protection at rest:
// Chromium writes the CryptoKey's raw bytes into the profile's IndexedDB files,
// so a copy of the profile folder can open the account key (docs/crypto.md).
import { type DBSchema, openDB } from 'idb';

import { fromBase64, toBase64 } from './bytes';
import { storage } from 'wxt/utils/storage';

interface KeystoreDb extends DBSchema {
  keys: { key: string; value: CryptoKey };
}

const DB_NAME = 'ubs-keystore';
const KEY_ID = 'device';

/** Whether the user chose to stay unlocked on this device. */
export const staySignedInItem = storage.defineItem<boolean>('local:staySignedIn', { fallback: false });

/** JSON `{iv, ct}` (base64): the account key sealed under the device's CryptoKey. */
export const persistedKeyItem = storage.defineItem<string | null>('local:persistedKey', { fallback: null });

function openKeystore() {
  return openDB<KeystoreDb>(DB_NAME, 1, {
    upgrade(db) {
      db.createObjectStore('keys');
    },
  });
}

async function deviceKey(create: boolean): Promise<CryptoKey | undefined> {
  const db = await openKeystore();
  try {
    const existing = await db.get('keys', KEY_ID);
    if (existing || !create) return existing;
    const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
    await db.put('keys', key, KEY_ID);
    return key;
  } finally {
    db.close();
  }
}

/** Seals `accountKey` for storage across restarts. */
export async function persistKey(accountKey: Uint8Array): Promise<void> {
  const key = (await deviceKey(true))!;
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ct = new Uint8Array(await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, key, accountKey as BufferSource));
  await persistedKeyItem.setValue(JSON.stringify({ iv: toBase64(iv), ct: toBase64(ct) }));
}

/** The persisted account key, or undefined if none (or it cannot be opened). */
export async function loadPersistedKey(): Promise<Uint8Array | undefined> {
  const stored = await persistedKeyItem.getValue();
  if (!stored) return undefined;
  try {
    const key = await deviceKey(false);
    if (!key) return undefined;
    const { iv, ct } = JSON.parse(stored) as { iv: string; ct: string };
    const plain = await crypto.subtle.decrypt(
      { name: 'AES-GCM', iv: fromBase64(iv) as BufferSource },
      key,
      fromBase64(ct) as BufferSource,
    );
    return new Uint8Array(plain);
  } catch (err) {
    console.warn('[ubs] could not open the stored key', err);
    return undefined;
  }
}

/** Forgets the persisted key and destroys the CryptoKey that sealed it. */
export async function clearPersistedKey(): Promise<void> {
  await persistedKeyItem.setValue(null);
  const db = await openKeystore();
  try {
    await db.delete('keys', KEY_ID);
  } finally {
    db.close();
  }
}
