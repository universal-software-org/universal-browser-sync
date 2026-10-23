// Account lifecycle on this device. Mirrors `ubs_client::Session` in Rust.
//
// - signup/login: derive login keys from the passphrase, talk to the server,
//   store the wrapped account key plus KDF inputs locally.
// - unlock: re-derive the KEK locally and unwrap; works offline.
// - lock: forget the account key. logout: also revoke this device.
import { type AccountKeys, ApiError, type NewPassphrase, type SessionResponse, SyncClient } from '@/api/client';
import {
  AccountKey,
  LoginKeys,
  RecoveryKey,
  defaultKdfParams,
  generateSalt,
  initCrypto,
  validateLoginKdfParams,
} from '@/crypto';
import { fromBase64, toBase64 } from '@/lib/bytes';
import { rememberServer } from '@/lib/known-servers';
import { MAX_DEVICE_NAME, sealDeviceMeta } from '@/lib/device-meta';
import { clearPersistedKey, loadPersistedKey, persistKey, staySignedInItem } from '@/lib/keystore';
import { type Credentials, type Status, WRONG_LOGIN } from '@/lib/messages';
import {
  type AccountState,
  type KdfParams,
  accountItem,
  accountKeyItem,
  clearAccountData,
  collectionSettingsItem,
  devicesItem,
  lastSyncItem,
} from '@/lib/storage';

export type BrowserName = 'firefox' | 'chrome' | 'other';

export class NotUnlockedError extends Error {
  constructor() {
    super('Sync is locked');
    this.name = 'NotUnlockedError';
  }
}

function deriveKeys(passphrase: string, salt: Uint8Array, kdf: KdfParams): LoginKeys {
  // Throws if a server handed out weakened parameters.
  return LoginKeys.derive(passphrase, salt, kdf.m_cost, kdf.t_cost, kdf.p_cost);
}

function normalizeServerUrl(url: string): string {
  const parsed = new URL(url.trim());
  const local = parsed.hostname === 'localhost' || parsed.hostname === '127.0.0.1';
  if (parsed.protocol !== 'https:' && !(parsed.protocol === 'http:' && local)) {
    throw new Error('The server must use https:// (http:// is allowed only for localhost)');
  }
  return parsed.origin;
}

/** Fresh salt, KDF parameters and wrap of the account key for a new passphrase. */
function newPassphraseMaterial(
  accountKey: AccountKey,
  passphrase: string,
): { material: NewPassphrase; salt: Uint8Array } {
  const [m_cost = 0, t_cost = 0, p_cost = 0] = defaultKdfParams();
  const kdf = { m_cost, t_cost, p_cost };
  const salt = generateSalt();
  const keys = deriveKeys(passphrase, salt, kdf);
  try {
    return {
      salt,
      material: {
        salt: toBase64(salt),
        kdf,
        auth_key: toBase64(keys.authKey()),
        wrapped_ak: toBase64(keys.wrapAccountKey(accountKey)),
      },
    };
  } finally {
    keys.free();
  }
}

export { normalizeServerUrl };

export class AccountManager {
  private key: AccountKey | undefined;
  private loading: Promise<AccountKey | undefined> | undefined;

  constructor(private readonly browserName: BrowserName) {}

  async status(): Promise<Status> {
    const account = await accountItem.getValue();
    if (!account) return { state: 'signedOut' };
    return {
      state: (await this.accountKey()) ? 'unlocked' : 'locked',
      login: account.login,
      serverUrl: account.serverUrl,
      deviceName: account.deviceName,
      lastSync: await lastSyncItem.getValue(),
      staySignedIn: await staySignedInItem.getValue(),
    };
  }

  /** Creates an account. Returns the recovery key, which must be shown to the user once. */
  async signup(c: Credentials): Promise<string> {
    await initCrypto();
    const serverUrl = normalizeServerUrl(c.serverUrl);
    const [m_cost = 0, t_cost = 0, p_cost = 0] = defaultKdfParams();
    const kdf = { m_cost, t_cost, p_cost };
    const salt = generateSalt();
    const keys = deriveKeys(c.passphrase, salt, kdf);
    const accountKey = AccountKey.generate();
    const recovery = RecoveryKey.generate();
    try {
      const wrappedAk = keys.wrapAccountKey(accountKey);
      const session = await new SyncClient(serverUrl).signup({
        login: c.login,
        salt: toBase64(salt),
        kdf,
        auth_key: toBase64(keys.authKey()),
        wrapped_ak: toBase64(wrappedAk),
        wrapped_ak_recovery: toBase64(recovery.wrapAccountKey(accountKey)),
        recovery_auth_key: toBase64(recovery.authKey()),
        invite: c.invite?.trim() || null,
      });
      await this.store({ serverUrl, login: c.login, deviceName: c.deviceName, kdf, salt, session }, accountKey);
      return recovery.toDisplay();
    } catch (err) {
      accountKey.free();
      if (err instanceof ApiError && err.code === 'invalid_invite') {
        throw new Error('This server needs a valid invite code to sign up');
      }
      throw err;
    } finally {
      keys.free();
      recovery.free();
    }
  }

  async login(c: Credentials): Promise<void> {
    await initCrypto();
    const serverUrl = normalizeServerUrl(c.serverUrl);
    const client = new SyncClient(serverUrl);
    const pre = await client.prelogin(c.login);
    const salt = fromBase64(pre.salt);
    // A server could serve weak parameters to make the auth key it receives cheaper to crack.
    validateLoginKdfParams(pre.kdf.m_cost, pre.kdf.t_cost, pre.kdf.p_cost);
    const keys = deriveKeys(c.passphrase, salt, pre.kdf);
    try {
      const session = await client.login({
        login: c.login,
        auth_key: toBase64(keys.authKey()),
      });
      const accountKey = keys.unwrapAccountKey(fromBase64(session.wrapped_ak));
      await this.store(
        { serverUrl, login: c.login, deviceName: c.deviceName, kdf: pre.kdf, salt, session },
        accountKey,
      );
    } catch (err) {
      if (err instanceof ApiError && err.code === 'invalid_credentials') throw new Error(WRONG_LOGIN);
      throw err;
    } finally {
      keys.free();
    }
  }

  /** Signs in with the recovery key and sets a new passphrase. */
  async recover(c: Credentials & { recoveryKey: string }): Promise<void> {
    await initCrypto();
    const serverUrl = normalizeServerUrl(c.serverUrl);
    const client = new SyncClient(serverUrl);
    let recovery: RecoveryKey;
    try {
      recovery = RecoveryKey.parse(c.recoveryKey);
    } catch {
      throw new Error('That is not a valid recovery key');
    }
    try {
      const recoveryAuthKey = toBase64(recovery.authKey());
      const start = await client.recoverStart(c.login, recoveryAuthKey).catch((err: unknown) => {
        if (err instanceof ApiError && err.code === 'invalid_credentials')
          throw new Error('Wrong login or recovery key');
        throw err;
      });
      const accountKey = recovery.unwrapAccountKey(fromBase64(start.wrapped_ak_recovery));
      const { material, salt } = newPassphraseMaterial(accountKey, c.passphrase);
      const session = await client.recoverFinish({
        login: c.login,
        recovery_auth_key: recoveryAuthKey,
        new: material,
      });
      await this.store(
        { serverUrl, login: c.login, deviceName: c.deviceName, kdf: material.kdf, salt, session },
        accountKey,
      );
    } finally {
      recovery.free();
    }
  }

  /** Changes the passphrase everywhere; other devices pick it up on their next sync. */
  async changePassphrase(current: string, next: string, signOutOthers = false): Promise<void> {
    const { account, key, client } = await this.requireUnlocked();
    const currentKeys = deriveKeys(current, fromBase64(account.salt), account.kdf);
    try {
      const { material } = newPassphraseMaterial(key, next);
      await client.changePassphrase(toBase64(currentKeys.authKey()), material, signOutOthers).catch((err: unknown) => {
        if (err instanceof ApiError && err.code === 'invalid_credentials')
          throw new Error('Current passphrase is wrong');
        throw err;
      });
      await accountItem.setValue({
        ...account,
        salt: material.salt,
        kdf: material.kdf,
        wrappedAk: material.wrapped_ak,
      });
    } finally {
      currentKeys.free();
    }
  }

  /** Follows passphrase changes made on other devices, so offline unlock uses the new one. */
  async refreshKeys(keys: AccountKeys): Promise<void> {
    const account = await accountItem.getValue();
    if (!account) return;
    if (account.salt === keys.salt && account.wrappedAk === keys.wrapped_ak) return;
    await accountItem.setValue({ ...account, salt: keys.salt, kdf: keys.kdf, wrappedAk: keys.wrapped_ak });
  }

  /** Stores the session a pairing produced. */
  async adoptPairedSession(
    serverUrl: string,
    deviceName: string,
    session: SessionResponse,
    keys: AccountKeys,
    accountKey: AccountKey,
  ): Promise<void> {
    const url = normalizeServerUrl(serverUrl);
    await this.store(
      { serverUrl: url, login: keys.login, deviceName, kdf: keys.kdf, salt: fromBase64(keys.salt), session },
      accountKey,
    );
  }

  async unlock(passphrase: string): Promise<void> {
    await initCrypto();
    const account = await accountItem.getValue();
    if (!account) throw new Error('Not signed in');
    const keys = deriveKeys(passphrase, fromBase64(account.salt), account.kdf);
    try {
      this.setKey(keys.unwrapAccountKey(fromBase64(account.wrappedAk)));
    } catch {
      throw new Error('Wrong passphrase');
    } finally {
      keys.free();
    }
    await this.saveKey();
  }

  async lock(): Promise<void> {
    this.setKey(undefined);
    await accountKeyItem.setValue(null);
    // Locking is explicit, so it also ends any "stay signed in" key; the next
    // unlock stores it again if the setting is still on.
    await clearPersistedKey();
  }

  /** Turns "stay signed in" on or off. Needs the device to be unlocked to turn on. */
  async setStaySignedIn(enabled: boolean): Promise<void> {
    if (enabled) {
      const key = await this.accountKey();
      if (!key) throw new NotUnlockedError();
      await persistKey(key.toBytes());
    } else {
      await clearPersistedKey();
    }
    await staySignedInItem.setValue(enabled);
  }

  /** Remembers the unlocked key: in session memory, and across restarts if chosen. */
  private async saveKey(): Promise<void> {
    const bytes = this.key!.toBytes();
    await accountKeyItem.setValue(toBase64(bytes));
    if (await staySignedInItem.getValue()) await persistKey(bytes);
  }

  /** Sends this device's name and browser, sealed under the account key. Also repairs a device whose upload failed. */
  async uploadOwnDeviceMeta(): Promise<void> {
    const { account, key, client } = await this.requireUnlocked();
    const meta = { name: account.deviceName, browser: this.browserName };
    await client.setDeviceMeta(account.deviceId, sealDeviceMeta(key, account.deviceId, meta));
  }

  /** Renames a device; renaming this one also updates the name it publishes. */
  async renameDevice(deviceId: string, name: string): Promise<void> {
    const trimmed = name.trim();
    if (trimmed.length < 1 || [...trimmed].length > MAX_DEVICE_NAME)
      throw new Error(`Use 1 to ${MAX_DEVICE_NAME} characters`);
    const { account, key, client } = await this.requireUnlocked();
    const current = deviceId === account.deviceId;
    // The browser of another device is whatever it last said it was.
    const known = (await devicesItem.getValue()).find((d) => d.id === deviceId);
    const browser = current ? this.browserName : (known?.browser ?? 'other');
    await client.setDeviceMeta(deviceId, sealDeviceMeta(key, deviceId, { name: trimmed, browser }));
    if (current) await accountItem.setValue({ ...account, deviceName: trimmed });
  }

  /** Revokes this device on the server (best effort) and forgets the account. */
  async logout(): Promise<void> {
    const account = await accountItem.getValue();
    if (account) {
      await this.client(account)
        .revokeDevice(account.deviceId)
        .catch((err: unknown) => console.warn('[ubs] could not revoke device on logout', err));
    }
    await this.forget();
  }

  /** Deletes the account on the server, then everything local. Needs the passphrase, not just this device's session. */
  async deleteAccount(confirmLogin: string, passphrase: string): Promise<void> {
    const { account, client } = await this.requireUnlocked();
    if (confirmLogin.trim().toLowerCase() !== account.login) throw new Error('Type your login to confirm');
    const keys = deriveKeys(passphrase, fromBase64(account.salt), account.kdf);
    try {
      await client.deleteAccount(toBase64(keys.authKey())).catch((err: unknown) => {
        if (err instanceof ApiError && err.code === 'invalid_credentials') throw new Error('Wrong passphrase');
        throw err;
      });
    } finally {
      keys.free();
    }
    await this.forget();
  }

  /** Drops all local account state, e.g. after the server says this device was revoked. */
  async forget(): Promise<void> {
    this.setKey(undefined);
    await clearAccountData();
  }

  /** The unlocked account key, restored from session storage after a background restart. */
  async accountKey(): Promise<AccountKey | undefined> {
    if (this.key) return this.key;
    // Concurrent callers must share one load: a second `setKey` would free the
    // key the first caller is already using.
    this.loading ??= this.loadKey().finally(() => (this.loading = undefined));
    return this.loading;
  }

  private async loadKey(): Promise<AccountKey | undefined> {
    // Session storage survives service-worker restarts; the persisted key also
    // survives closing the browser, if the user chose "stay signed in".
    const session = await accountKeyItem.getValue();
    const bytes = session
      ? fromBase64(session)
      : (await staySignedInItem.getValue())
        ? await loadPersistedKey()
        : undefined;
    if (!bytes) return this.key;
    await initCrypto();
    if (!this.key) {
      this.setKey(AccountKey.fromBytes(bytes));
      if (!session) await accountKeyItem.setValue(toBase64(bytes));
    }
    return this.key;
  }

  async requireUnlocked(): Promise<{ account: AccountState; key: AccountKey; client: SyncClient }> {
    const account = await accountItem.getValue();
    const key = await this.accountKey();
    if (!account || !key) throw new NotUnlockedError();
    return { account, key, client: this.client(account) };
  }

  private client(account: AccountState): SyncClient {
    return new SyncClient(account.serverUrl, account.deviceToken);
  }

  private setKey(key: AccountKey | undefined): void {
    if (this.key !== key) this.key?.free();
    this.key = key;
  }

  private async store(
    s: {
      serverUrl: string;
      login: string;
      deviceName: string;
      kdf: KdfParams;
      salt: Uint8Array;
      session: { account_id: string; device_id: string; device_token: string; wrapped_ak: string };
    },
    accountKey: AccountKey,
  ): Promise<void> {
    // A different account may have been signed in before; start clean.
    await clearAccountData();
    await rememberServer(s.serverUrl);
    await accountItem.setValue({
      serverUrl: s.serverUrl,
      login: s.login.trim().toLowerCase(),
      accountId: s.session.account_id,
      deviceId: s.session.device_id,
      deviceName: s.deviceName,
      deviceToken: s.session.device_token,
      salt: toBase64(s.salt),
      kdf: s.kdf,
      wrappedAk: s.session.wrapped_ak,
    });
    // A new device starts with nothing syncing; the user opts in from the options page.
    await collectionSettingsItem.setValue({ tabs: false, history: false, bookmarks: false });
    this.setKey(accountKey);
    await this.saveKey();
    // The server issued the device ID only now, and never sees the name in the clear.
    await this.uploadOwnDeviceMeta().catch((err: unknown) => console.warn('[ubs] could not set the device name', err));
  }
}
