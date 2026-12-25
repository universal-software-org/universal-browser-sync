// Seals history queue entries to a public key. Visits are queued even while the extension is
// locked, when there is no account key, so entries can't be sealed under it; only an unlocked
// device, which can open the private key, reads the queue back.
//
// ECDH P-256, HKDF-SHA256 and AES-256-GCM, all WebCrypto. Each background lifetime makes one
// ephemeral key pair and derives one AES key from it, kept in memory only, so queueing a visit is
// one AES encryption. The private key is stored sealed under the account key.
import { storage } from 'wxt/utils/storage';

import { fromBase64, toBase64 } from './bytes';

import type { AccountKey } from '@/crypto';

export interface QueueKeyPair {
  /** base64 raw P-256 public key. */
  publicKey: string;
  /** base64 PKCS#8 private key, sealed under the account key. */
  sealedPrivateKey: string;
}

/** Tied to the account: cleared on sign-out. */
export const historyQueueKeyItem = storage.defineItem<QueueKeyPair | null>('local:historyQueueKey', {
  fallback: null,
});

export interface SealedEntry {
  /** base64 raw ephemeral public key. */
  epk: string;
  iv: Uint8Array;
  ct: Uint8Array;
}

export interface QueueSealer {
  /** null when there is no key pair yet (never unlocked since signing in). */
  seal(plaintext: Uint8Array): Promise<SealedEntry | null>;
}

export interface QueueOpener {
  open(entry: SealedEntry): Promise<Uint8Array>;
}

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

const CURVE = { name: 'ECDH', namedCurve: 'P-256' } as const;
const INFO = new TextEncoder().encode('ubs/v1/local/history-queue');
/** The private key is sealed like a record of this (local-only) collection. */
const KEY_COLLECTION = 'local/history-queue-key';
const KEY_RECORD = 'private-key';
const KEY_SCHEMA = 1;

export class HistoryQueueKey implements QueueSealer {
  private session: Promise<{ epk: string; aes: CryptoKey } | null> | undefined;
  private creating: Promise<void> | undefined;

  constructor(private readonly item: Item<QueueKeyPair | null> = historyQueueKeyItem) {}

  /** Makes the key pair if there is none. */
  ensure(accountKey: AccountKey): Promise<void> {
    this.creating ??= this.create(accountKey).finally(() => (this.creating = undefined));
    return this.creating;
  }

  private async create(accountKey: AccountKey): Promise<void> {
    const stored = await this.item.getValue();
    if (stored) return;
    const pair = await crypto.subtle.generateKey(CURVE, true, ['deriveBits']);
    const publicKey = new Uint8Array(await crypto.subtle.exportKey('raw', pair.publicKey));
    const pkcs8 = new Uint8Array(await crypto.subtle.exportKey('pkcs8', pair.privateKey));
    const keys = accountKey.collection(KEY_COLLECTION);
    try {
      const sealed = keys.encrypt(KEY_RECORD, KEY_SCHEMA, pkcs8);
      await this.item.setValue({ publicKey: toBase64(publicKey), sealedPrivateKey: toBase64(sealed) });
    } finally {
      keys.free();
      pkcs8.fill(0);
    }
    // A session started before (with no key, or another account's) must not be reused.
    this.session = undefined;
  }

  /** Drops the in-memory ephemeral session key (called on sign-out). */
  reset(): void {
    this.session = undefined;
  }

  async seal(plaintext: Uint8Array): Promise<SealedEntry | null> {
    this.session ??= this.startSession();
    const session = await this.session;
    if (!session) {
      this.session = undefined;
      return null;
    }
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const ct = await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv, additionalData: INFO },
      session.aes,
      plaintext as BufferSource,
    );
    return { epk: session.epk, iv, ct: new Uint8Array(ct) };
  }

  private async startSession(): Promise<{ epk: string; aes: CryptoKey } | null> {
    const stored = await this.item.getValue();
    if (!stored) return null;
    const recipient = await crypto.subtle.importKey(
      'raw',
      fromBase64(stored.publicKey) as BufferSource,
      CURVE,
      false,
      [],
    );
    const ephemeral = await crypto.subtle.generateKey(CURVE, true, ['deriveBits']);
    const epk = toBase64(new Uint8Array(await crypto.subtle.exportKey('raw', ephemeral.publicKey)));
    return { epk, aes: await deriveAes(ephemeral.privateKey, recipient, epk, 'encrypt') };
  }

  /** Opens entries for one sync. The private key is unsealed here and goes with the opener. */
  async opener(accountKey: AccountKey): Promise<QueueOpener> {
    const stored = await this.item.getValue();
    if (!stored) throw new Error('The history queue has no key yet');
    const keys = accountKey.collection(KEY_COLLECTION);
    let pkcs8: Uint8Array;
    try {
      pkcs8 = keys.decrypt(KEY_RECORD, KEY_SCHEMA, fromBase64(stored.sealedPrivateKey));
    } finally {
      keys.free();
    }
    const privateKey = await crypto.subtle.importKey('pkcs8', pkcs8 as BufferSource, CURVE, false, ['deriveBits']);
    pkcs8.fill(0);
    const aesByEpk = new Map<string, Promise<CryptoKey>>();
    return {
      async open(entry) {
        let aes = aesByEpk.get(entry.epk);
        if (!aes) {
          aes = crypto.subtle
            .importKey('raw', fromBase64(entry.epk) as BufferSource, CURVE, false, [])
            .then((sender) => deriveAes(privateKey, sender, entry.epk, 'decrypt'));
          aesByEpk.set(entry.epk, aes);
        }
        const plain = await crypto.subtle.decrypt(
          { name: 'AES-GCM', iv: entry.iv as BufferSource, additionalData: INFO },
          await aes,
          entry.ct as BufferSource,
        );
        return new Uint8Array(plain);
      },
    };
  }
}

async function deriveAes(
  privateKey: CryptoKey,
  publicKey: CryptoKey,
  epk: string,
  usage: 'encrypt' | 'decrypt',
): Promise<CryptoKey> {
  const shared = await crypto.subtle.deriveBits({ name: 'ECDH', public: publicKey }, privateKey, 256);
  const ikm = await crypto.subtle.importKey('raw', shared, 'HKDF', false, ['deriveKey']);
  return crypto.subtle.deriveKey(
    { name: 'HKDF', hash: 'SHA-256', salt: fromBase64(epk) as BufferSource, info: INFO },
    ikm,
    { name: 'AES-GCM', length: 256 },
    false,
    [usage],
  );
}

/** The background's one queue key; the history store and the syncer share it. */
export const historyQueueKey = new HistoryQueueKey();
