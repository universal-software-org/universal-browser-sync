// Account lifecycle on this device. Mirrors `ubs_client::Session` in Rust.
//
// - signup/login: derive login keys from the passphrase, talk to the server,
//   store the wrapped account key plus KDF inputs locally.
// - unlock: re-derive the KEK locally and unwrap; works offline.
// - lock: forget the account key. logout: also revoke this device.
import { Serial } from '@/lib/serial';
import { isPrivateHost } from '@/lib/server-url';
import { type AccountKeys, ApiError, type NewPassphrase, type SessionResponse, SyncClient } from '@/api/client';
import { type Tunnel, tunnelledFetch } from '@/api/tunnel';
import {
  AccountKey,
  LoginKeys,
  RecoveryKey,
  defaultKdfAlg,
  defaultKdfParams,
  generateSalt,
  initCrypto,
  validateLoginKdfParams,
} from '@/crypto';
import { fromBase64, toBase64 } from '@/lib/bytes';
import { isCell, joinToken, splitToken } from '@/lib/cell';
import { rememberServer } from '@/lib/known-servers';
import { MAX_DEVICE_NAME, sealDeviceMeta } from '@/lib/device-meta';
import { clearPersistedKey, loadPersistedKey, persistKey, staySignedInItem } from '@/lib/keystore';
import { type Credentials, type Status, TOO_MANY_ATTEMPTS, WRONG_LOGIN } from '@/lib/messages';
import { accountKeyItem, clearAccountData, collectionSettingsItem } from '@/lib/storage';
import {
  type AccountState,
  type KdfParams,
  accountItem,
  devicesItem,
  lastSyncItem,
  receiveFilesItem,
  signOutNoticeItem,
} from '@/lib/page-state';

export type BrowserName = 'firefox' | 'chrome' | 'other';

export class NotUnlockedError extends Error {
  constructor() {
    super('Sync is locked');
    this.name = 'NotUnlockedError';
  }
}

/** The KDF new accounts and passphrases use. */
function defaultKdf(): KdfParams {
  const [m_cost = 0, t_cost = 0, p_cost = 0] = defaultKdfParams();
  return { alg: defaultKdfAlg(), m_cost, t_cost, p_cost };
}

// Every client creates accounts at the default parameters, so anything weaker came from a
// server wanting an auth key that is cheaper to crack.
function validateLoginKdf(kdf: KdfParams): void {
  validateLoginKdfParams(kdf.alg, kdf.m_cost, kdf.t_cost, kdf.p_cost);
}

function deriveKeys(passphrase: string, salt: Uint8Array, kdf: KdfParams): LoginKeys {
  // This covers every path, not just login.
  validateLoginKdf(kdf);
  return LoginKeys.derive(passphrase, salt, kdf.alg, kdf.m_cost, kdf.t_cost, kdf.p_cost);
}

/**
 * Login keys for `passphrase`, checked here before anything derived from it goes to the server:
 * they must unwrap this device's copy of the account key to the key it holds. A wrong passphrase
 * fails without a request, and so do a salt or wrap a server swapped in through `/accounts/me`.
 */
function proveLoginKeys(passphrase: string, account: AccountState, key: AccountKey, wrong: string): LoginKeys {
  const keys = deriveKeys(passphrase, fromBase64(account.salt), account.kdf);
  let matches = false;
  try {
    const unwrapped = keys.unwrapAccountKey(fromBase64(account.wrappedAk));
    matches = sameBytes(unwrapped.toBytes(), key.toBytes());
    unwrapped.free();
  } catch {
    // Doesn't unwrap: wrong passphrase.
  }
  if (!matches) {
    keys.free();
    throw new Error(wrong);
  }
  return keys;
}

function sameBytes(a: Uint8Array, b: Uint8Array): boolean {
  return a.length === b.length && a.every((x, i) => x === b[i]);
}

/** A sign-in's failure as the user should read it: `wrong` for bad credentials. */
function signInError(err: unknown, wrong: string): unknown {
  if (!(err instanceof ApiError)) return err;
  if (err.code === 'invalid_credentials') return new Error(wrong);
  if (err.code === 'too_many_attempts') return new Error(TOO_MANY_ATTEMPTS);
  return err;
}

/** The form the server stores a login in (`ubs_proto::normalize_login`): lowercased, NFKC, trimmed. */
function normalizeLogin(login: string): string {
  return login.toLowerCase().normalize('NFKC').trim();
}

function normalizeServerUrl(url: string): string {
  const parsed = new URL(url.trim());
  if (parsed.protocol !== 'https:' && !(parsed.protocol === 'http:' && isPrivateHost(parsed.hostname))) {
    throw new Error('The server must use https:// (http:// is allowed only on your local network)');
  }
  return parsed.origin;
}

/** Fresh salt, KDF parameters and wrap of the account key for a new passphrase. */
function newPassphraseMaterial(
  accountKey: AccountKey,
  passphrase: string,
): { material: NewPassphrase; salt: Uint8Array } {
  const kdf = defaultKdf();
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
  /**
   * Every write of the stored account, one at a time. A write that read the account before
   * a network call can't then bring back an account that was forgotten meanwhile.
   */
  private readonly accountWrites = new Serial();
  /** The sign-out in progress after the server rejected a token, shared by every request that saw it. */
  private revoking: Promise<void> | undefined;
  /** Set while the user signs out or deletes the account here, which then isn't news to show them. */
  private signingOut = false;
  /** Runs after the server signed this device out (see `revoked`). */
  onRevoked: () => Promise<void> = async () => undefined;
  /** The device token changed after the account moved to another cell. */
  onMoved: () => Promise<void> = async () => undefined;

  /** The open push channel of the device `token` belongs to, which carries its requests. */
  tunnel: (token: string) => Tunnel | undefined = () => undefined;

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
    const kdf = defaultKdf();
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
      throw signInError(err, WRONG_LOGIN);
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
      throw new Error('That isn’t a valid recovery key. Check it for typos.');
    }
    try {
      const recoveryAuthKey = toBase64(recovery.authKey());
      const start = await client.recoverStart(c.login, recoveryAuthKey).catch((err: unknown) => {
        throw signInError(err, 'Wrong login or recovery key');
      });
      const accountKey = recovery.unwrapAccountKey(fromBase64(start.wrapped_ak_recovery));
      const { material, salt } = newPassphraseMaterial(accountKey, c.passphrase);
      const session = await client
        .recoverFinish({
          login: c.login,
          recovery_auth_key: recoveryAuthKey,
          new: material,
        })
        .catch((err: unknown) => {
          throw signInError(err, 'Wrong login or recovery key');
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
    const currentKeys = proveLoginKeys(current, account, key, 'Current passphrase is wrong');
    try {
      const { material } = newPassphraseMaterial(key, next);
      await client.changePassphrase(toBase64(currentKeys.authKey()), material, signOutOthers).catch((err: unknown) => {
        if (err instanceof ApiError && err.code === 'invalid_credentials')
          throw new Error('Current passphrase is wrong');
        throw err;
      });
      await this.updateAccount(account.deviceToken, {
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
    validateLoginKdf(keys.kdf);
    await this.updateAccount(account.deviceToken, { salt: keys.salt, kdf: keys.kdf, wrappedAk: keys.wrapped_ak });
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
    validateLoginKdf(keys.kdf);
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

  /**
   * Sends this device's name, browser and whether it accepts files, sealed under the account key.
   * Also repairs a device whose upload failed.
   */
  async uploadOwnDeviceMeta(): Promise<void> {
    const { account, key, client } = await this.requireUnlocked();
    const meta = { name: account.deviceName, browser: this.browserName, files: await receiveFilesItem.getValue() };
    await client.setDeviceMeta(account.deviceId, sealDeviceMeta(key, account.deviceId, meta));
  }

  /** Renames a device; renaming this one also updates the name it publishes. */
  async renameDevice(deviceId: string, name: string): Promise<void> {
    const trimmed = name.trim();
    if (trimmed.length < 1 || [...trimmed].length > MAX_DEVICE_NAME)
      throw new Error(`Use 1 to ${MAX_DEVICE_NAME} characters`);
    const { account, key, client } = await this.requireUnlocked();
    const current = deviceId === account.deviceId;
    // The browser of another device, and whether it accepts files, are whatever it last said.
    const known = (await devicesItem.getValue()).find((d) => d.id === deviceId);
    const browser = current ? this.browserName : (known?.browser ?? 'other');
    const files = current ? await receiveFilesItem.getValue() : (known?.receivesFiles ?? false);
    await client.setDeviceMeta(deviceId, sealDeviceMeta(key, deviceId, { name: trimmed, browser, files }));
    if (current) await this.updateAccount(account.deviceToken, { deviceName: trimmed });
  }

  /** Revokes this device on the server (best effort) and forgets the account. */
  async logout(): Promise<void> {
    await this.signOutHere(async () => {
      const account = await accountItem.getValue();
      if (account) {
        await this.client(account)
          .revokeDevice(account.deviceId)
          .catch((err: unknown) => console.warn('[ubs] could not revoke device on logout', err));
      }
    });
  }

  /** Deletes the account on the server, then everything local. Needs the passphrase, not just this device's session. */
  async deleteAccount(confirmLogin: string, passphrase: string): Promise<void> {
    const { account, key, client } = await this.requireUnlocked();
    if (normalizeLogin(confirmLogin) !== account.login) throw new Error('Type your login to confirm');
    const keys = proveLoginKeys(passphrase, account, key, 'Wrong passphrase');
    try {
      await this.signOutHere(() =>
        client.deleteAccount(toBase64(keys.authKey())).catch((err: unknown) => {
          if (err instanceof ApiError && err.code === 'invalid_credentials') throw new Error('Wrong passphrase');
          throw err;
        }),
      );
    } finally {
      keys.free();
    }
  }

  /**
   * Runs `fn`, which ends this device's session on the server, then forgets the account. Requests
   * already in flight get 401s meanwhile; those don't count as being signed out from elsewhere.
   */
  private async signOutHere(fn: () => Promise<unknown>): Promise<void> {
    this.signingOut = true;
    try {
      await fn();
      await this.forget();
    } finally {
      this.signingOut = false;
    }
  }

  /** Drops all local account state. */
  async forget(): Promise<void> {
    await this.writeAccount(async () => {
      this.setKey(undefined);
      await clearAccountData();
    });
  }

  /**
   * The server rejected `token`: this device was removed on another device, or the account
   * deleted. Signs out, unless that token is no longer the one signed in, and keeps a notice
   * for the pages to show. Every request that sees the rejection may call this; they share one
   * sign-out.
   */
  revoked(token: string): Promise<void> {
    this.revoking ??= this.signOutRevoked(token).finally(() => (this.revoking = undefined));
    return this.revoking;
  }

  private async signOutRevoked(token: string): Promise<void> {
    const signedOut = await this.writeAccount(async () => {
      if (this.signingOut || (await accountItem.getValue())?.deviceToken !== token) return false;
      this.setKey(undefined);
      await clearAccountData();
      await signOutNoticeItem.setValue({ reason: 'revoked', at: Date.now() });
      return true;
    });
    if (signedOut) await this.onRevoked();
  }

  /**
   * The server said the account moved to `cell`: the same token secret works there. Every
   * request that sees it may call this; once the token has changed, later calls do nothing.
   */
  async moved(token: string, cell: string): Promise<void> {
    const parts = splitToken(token);
    if (!parts || !isCell(cell) || parts.cell === cell) return;
    const moved = await this.writeAccount(async () => {
      const account = await accountItem.getValue();
      if (account?.deviceToken !== token) return false;
      await accountItem.setValue({ ...account, deviceToken: joinToken(cell, parts.secret) });
      return true;
    });
    if (moved) await this.onMoved();
  }

  /** Changes fields of the stored account, if `token` is still the one signed in. */
  private updateAccount(token: string, changes: Partial<AccountState>): Promise<void> {
    return this.writeAccount(async () => {
      const account = await accountItem.getValue();
      if (account?.deviceToken === token) await accountItem.setValue({ ...account, ...changes });
    });
  }

  private writeAccount<T>(fn: () => Promise<T>): Promise<T> {
    return this.accountWrites.run(fn);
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
    const token = account.deviceToken;
    return new SyncClient(
      account.serverUrl,
      token,
      () => void this.revoked(token),
      (cell) => void this.moved(token, cell),
      tunnelledFetch(
        account.serverUrl,
        () => this.tunnel(token),
        (input, init) => fetch(input, init),
      ),
    );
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
    await this.writeAccount(async () => {
      // A different account may have been signed in before; start clean.
      await clearAccountData();
      await signOutNoticeItem.setValue(null);
      await accountItem.setValue({
        serverUrl: s.serverUrl,
        login: normalizeLogin(s.login),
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
    });
    await rememberServer(s.serverUrl);
    // The server issued the device ID only now, and never sees the name in the clear.
    await this.uploadOwnDeviceMeta().catch((err: unknown) => console.warn('[ubs] could not set the device name', err));
  }
}
