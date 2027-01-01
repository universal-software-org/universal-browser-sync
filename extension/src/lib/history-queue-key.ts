// Seals history queue entries to a hybrid X25519 + ML-KEM-768 public key (in ubs-crypto WASM).
// Visits are queued even while the extension is locked, when there is no account key, so entries
// can't be sealed under it; only an unlocked device, which can open the private key, reads the
// queue back.
//
// Each background lifetime performs one hybrid encapsulation and derives one XChaCha20-Poly1305
// key, kept in memory only, so queueing a visit is a single symmetric encryption. The private key
// is stored sealed under the account key.
import { storage } from 'wxt/utils/storage';

import { fromBase64, toBase64 } from './bytes';

import {
  type AccountKey,
  QueueKeypair,
  QueueOpener as WasmQueueOpener,
  QueueSealer as WasmQueueSealer,
  initCrypto,
} from '@/crypto';

const KEY_VERSION = 2;
const ENTRY_VERSION = 1;

export interface QueueKeyPair {
  version: typeof KEY_VERSION;
  /** base64 hybrid public key (`[version(1) || x25519_pub(32) || mlkem768_ek(1184)]`). */
  publicKey: string;
  /** base64 hybrid private key, sealed under the account key. */
  sealedPrivateKey: string;
}

/** Tied to the account: cleared on sign-out. */
export const historyQueueKeyItem = storage.defineItem<QueueKeyPair | null>('local:historyQueueKey', {
  fallback: null,
});

export interface SealedEntry {
  version: typeof ENTRY_VERSION;
  /** Hybrid encapsulation header (`[version(1) || eph_x25519_pub(32) || mlkem768_ct(1088)]`). */
  encap: Uint8Array;
  /** Version-1 XChaCha20-Poly1305 envelope bound to `encap`. */
  envelope: Uint8Array;
}

export interface QueueSealer {
  /** null when there is no current-version key pair yet (never unlocked since signing in). */
  seal(plaintext: Uint8Array): Promise<SealedEntry | null>;
}

export interface QueueOpener {
  open(entry: SealedEntry): Promise<Uint8Array>;
}

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

/** The private key is sealed like a record of this (local-only) collection. */
const KEY_COLLECTION = 'local/history-queue-key';
const KEY_RECORD = 'private-key';
const KEY_SCHEMA = 2;

export class HistoryQueueKey implements QueueSealer {
  private session: Promise<{ encap: Uint8Array; sealer: WasmQueueSealer } | null> | undefined;
  private creating: Promise<void> | undefined;

  constructor(private readonly item: Item<QueueKeyPair | null> = historyQueueKeyItem) {}

  /** Makes the key pair if there is none (or replaces an older format). */
  ensure(accountKey: AccountKey): Promise<void> {
    this.creating ??= this.create(accountKey).finally(() => (this.creating = undefined));
    return this.creating;
  }

  private async create(accountKey: AccountKey): Promise<void> {
    const stored = await this.item.getValue();
    if (stored?.version === KEY_VERSION) return;
    await initCrypto();
    const pair = QueueKeypair.generate();
    const keys = accountKey.collection(KEY_COLLECTION);
    let privateKey: Uint8Array | undefined;
    try {
      const publicKey = pair.publicKey();
      privateKey = pair.privateKey();
      const sealed = keys.encrypt(KEY_RECORD, KEY_SCHEMA, privateKey);
      await this.item.setValue({
        version: KEY_VERSION,
        publicKey: toBase64(publicKey),
        sealedPrivateKey: toBase64(sealed),
      });
    } finally {
      pair.free();
      keys.free();
      privateKey?.fill(0);
    }
    // A session started before (with no key, or another account's) must not be reused.
    this.reset();
  }

  /** Drops the in-memory ephemeral session key (called on sign-out). */
  reset(): void {
    const prev = this.session;
    this.session = undefined;
    void prev?.then((s) => s?.sealer.free());
  }

  async seal(plaintext: Uint8Array): Promise<SealedEntry | null> {
    this.session ??= this.startSession();
    const session = await this.session;
    if (!session) {
      this.session = undefined;
      return null;
    }
    return {
      version: ENTRY_VERSION,
      encap: session.encap,
      envelope: session.sealer.seal(plaintext),
    };
  }

  private async startSession(): Promise<{ encap: Uint8Array; sealer: WasmQueueSealer } | null> {
    const stored = await this.item.getValue();
    if (stored?.version !== KEY_VERSION) return null;
    await initCrypto();
    const sealer = WasmQueueSealer.start(fromBase64(stored.publicKey));
    return { encap: sealer.encap(), sealer };
  }

  /** Opens entries for one sync. The private key is unsealed here and goes with the opener. */
  async opener(accountKey: AccountKey): Promise<QueueOpener> {
    const stored = await this.item.getValue();
    if (stored?.version !== KEY_VERSION) throw new Error('The history queue has no key yet');
    await initCrypto();
    const keys = accountKey.collection(KEY_COLLECTION);
    let privateKey: Uint8Array;
    try {
      privateKey = keys.decrypt(KEY_RECORD, KEY_SCHEMA, fromBase64(stored.sealedPrivateKey));
    } finally {
      keys.free();
    }
    let wasmOpener: WasmQueueOpener;
    try {
      wasmOpener = WasmQueueOpener.fromPrivateKey(privateKey);
    } finally {
      privateKey.fill(0);
    }
    return {
      async open(entry) {
        if (entry.version !== ENTRY_VERSION) {
          throw new Error('unknown history queue entry version');
        }
        return wasmOpener.open(entry.encap, entry.envelope);
      },
    };
  }
}

/** The background's one queue key; the history store and the syncer share it. */
export const historyQueueKey = new HistoryQueueKey();
