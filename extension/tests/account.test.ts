import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { SyncClient } from '@/api/client';
import { AccountManager } from '@/background/account';
import { Syncer } from '@/background/sync';
import { LoginKeys } from '@/crypto';
import { openDevices } from '@/lib/device-meta';
import { toBase64 } from '@/lib/bytes';
import { persistedKeyItem } from '@/lib/keystore';
import { TOO_MANY_ATTEMPTS, WRONG_LOGIN } from '@/lib/messages';
import { accountKeyItem, collectionSettingsItem } from '@/lib/storage';
import { accountItem, signOutNoticeItem } from '@/lib/page-state';

import { FakeBookmarks } from './fake-bookmarks';
import { PASSPHRASE, addDevice, serverUrl, uniqueLogin } from './helpers';

function creds(login: string, passphrase = PASSPHRASE) {
  return { serverUrl: serverUrl(), login, passphrase, deviceName: 'Test browser' };
}

describe('AccountManager', () => {
  it('signs up, locks, unlocks and rejects a wrong passphrase', async () => {
    const account = new AccountManager('firefox');
    const recovery = await account.signup(creds(uniqueLogin()));
    expect(recovery).toMatch(/^([A-Z2-7]{4}-){13}[A-Z2-7]{4}$/);
    expect((await account.status()).state).toBe('unlocked');
    // The unlocked key lives only in session storage.
    expect(await accountKeyItem.getValue()).not.toBeNull();
    expect(JSON.stringify(await accountItem.getValue())).not.toContain(await accountKeyItem.getValue());

    await account.lock();
    expect((await account.status()).state).toBe('locked');
    expect(await accountKeyItem.getValue()).toBeNull();
    await expect(account.unlock('wrong passphrase')).rejects.toThrow('Wrong passphrase');
    await account.unlock(PASSPHRASE);
    expect((await account.status()).state).toBe('unlocked');
  });

  it('restores the unlocked key after a background restart', async () => {
    await new AccountManager('chrome').signup(creds(uniqueLogin()));
    // A fresh manager models a restarted service worker: memory is gone, session storage is not.
    const restarted = new AccountManager('chrome');
    expect((await restarted.status()).state).toBe('unlocked');
  });

  it('stays unlocked across a browser restart only when asked to', async () => {
    const account = new AccountManager('firefox');
    await account.signup(creds(uniqueLogin()));
    const key = (await account.accountKey())!.toBytes();

    // Browser closed: session storage is wiped, local storage and IndexedDB are not.
    await accountKeyItem.setValue(null);
    expect((await new AccountManager('firefox').status()).state).toBe('locked');

    await account.setStaySignedIn(true);
    expect(await account.status()).toMatchObject({ staySignedIn: true });
    expect(await persistedKeyItem.getValue()).not.toContain(Buffer.from(key).toString('base64'));
    await accountKeyItem.setValue(null);
    const restarted = new AccountManager('firefox');
    expect((await restarted.status()).state).toBe('unlocked');
    expect((await restarted.accountKey())!.toBytes()).toEqual(key);

    // An explicit lock ends it; unlocking stores the key again.
    await restarted.lock();
    await accountKeyItem.setValue(null);
    expect((await new AccountManager('firefox').status()).state).toBe('locked');
    await restarted.unlock(PASSPHRASE);
    await accountKeyItem.setValue(null);
    expect((await new AccountManager('firefox').status()).state).toBe('unlocked');

    await restarted.setStaySignedIn(false);
    await accountKeyItem.setValue(null);
    expect((await new AccountManager('firefox').status()).state).toBe('locked');
  });

  it('gives a second device the same account key', async () => {
    const login = uniqueLogin();
    const first = new AccountManager('firefox');
    await first.signup(creds(login));
    const firstKey = (await first.accountKey())!.toBytes();

    fakeBrowser.reset(); // a different browser profile
    const second = new AccountManager('chrome');
    await second.login(creds(login));
    expect((await second.accountKey())!.toBytes()).toEqual(firstKey);
    await expect(new AccountManager('chrome').login(creds(login, 'wrong'))).rejects.toThrow(
      'Wrong login or passphrase',
    );
  });

  it('refuses key material a server weakened or swapped', async () => {
    const account = new AccountManager('firefox');
    await account.signup(creds(uniqueLogin()));
    const stored = (await accountItem.getValue())!;
    const keys = await new SyncClient(serverUrl(), stored.deviceToken).state();

    // Weakened parameters are never adopted.
    await expect(
      account.refreshKeys({
        ...keys.identity!.account,
        salt: toBase64(new Uint8Array(16)),
        kdf: { alg: 'argon2id', m_cost: 19456, t_cost: 2, p_cost: 1 },
      }),
    ).rejects.toThrow();
    expect(await accountItem.getValue()).toEqual(stored);

    // A swapped salt means the passphrase no longer proves itself here, so nothing goes out.
    await accountItem.setValue({ ...stored, salt: toBase64(new Uint8Array(16)) });
    await expect(account.changePassphrase(PASSPHRASE, 'lantern quiver mosaic thimble')).rejects.toThrow(
      'Current passphrase is wrong',
    );
  });

  it('suggests pairing when sign-ins for a login are throttled', async () => {
    const login = uniqueLogin();
    // The test server allows 10 failures per login per minute.
    for (let i = 0; i < 10; i++) {
      await expect(new AccountManager('chrome').login(creds(login, 'wrong'))).rejects.toThrow(WRONG_LOGIN);
    }
    await expect(new AccountManager('chrome').login(creds(login))).rejects.toThrow(TOO_MANY_ATTEMPTS);
  }, 60_000);

  it('revokes the device on logout', async () => {
    const account = new AccountManager('firefox');
    await account.signup(creds(uniqueLogin()));
    const token = (await accountItem.getValue())!.deviceToken;
    await account.logout();
    expect((await account.status()).state).toBe('signedOut');
    await expect(new SyncClient(serverUrl(), token).devices()).rejects.toMatchObject({ status: 401 });
  });

  it('deletes the account only after the login is typed to confirm', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    await account.signup(creds(login));
    const token = (await accountItem.getValue())!.deviceToken;
    const usage = await new SyncClient(serverUrl(), token).usage();
    expect(usage.quota_bytes).toBeGreaterThan(0);

    await expect(account.deleteAccount('someone-else@example.com', PASSPHRASE)).rejects.toThrow(
      'Type your login to confirm',
    );
    // The device's session alone is not enough.
    await expect(account.deleteAccount(login, 'not the passphrase')).rejects.toThrow('Wrong passphrase');
    expect((await account.status()).state).toBe('unlocked');
    await account.deleteAccount(login.toUpperCase(), PASSPHRASE);
    expect((await account.status()).state).toBe('signedOut');
    await expect(new SyncClient(serverUrl(), token).devices()).rejects.toMatchObject({ status: 401 });
    // The login is free again.
    await new AccountManager('firefox').signup(creds(login));
  });

  it('signs out the other devices when the passphrase changes, if asked', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    await account.signup(creds(login));
    const kept = await addDevice({ login });
    await account.changePassphrase(PASSPHRASE, 'a second passphrase', false);
    await expect(kept.client.devices()).resolves.toHaveLength(2);

    await account.changePassphrase('a second passphrase', 'a third passphrase', true);
    await expect(kept.client.devices()).rejects.toMatchObject({ status: 401 });
    expect((await account.status()).state).toBe('unlocked');
  });

  it('refuses plain http to a public address', async () => {
    const account = new AccountManager('firefox');
    await expect(account.signup({ ...creds(uniqueLogin()), serverUrl: 'http://sync.example.com' })).rejects.toThrow(
      /https/,
    );
  });

  it('refuses KDF parameters a server weakened', () => {
    expect(() => LoginKeys.derive('pw', new Uint8Array(16), 'argon2id', 1024, 1, 1)).toThrow(/minimum/);
  });

  it('refuses a KDF it does not know', () => {
    expect(() => LoginKeys.derive('pw', new Uint8Array(16), 'scrypt', 64 * 1024, 3, 1)).toThrow(/unsupported KDF/);
  });
});

describe('Syncer', () => {
  beforeEach(() => {
    // The fake browser has no history backend; an empty history is enough here.
    vi.spyOn(fakeBrowser.history, 'search').mockImplementation((async () => []) as never);
    // Nor a bookmarks backend: delegate to the in-memory one the bookmark tests use.
    const bookmarks = new FakeBookmarks('firefox');
    vi.spyOn(fakeBrowser.bookmarks, 'getTree').mockImplementation((() => bookmarks.getTree()) as never);
  });

  it('syncs the open tabs of a signed-in device', async () => {
    const account = new AccountManager('firefox');
    await account.signup(creds(uniqueLogin()));
    const outcome = await new Syncer(account, 'firefox').syncAll();
    expect(outcome.error).toBeUndefined();
  });

  it('renames a device on the server and locally', async () => {
    const account = new AccountManager('firefox');
    await account.signup(creds(uniqueLogin()));
    const { deviceId, deviceToken } = (await accountItem.getValue())!;
    await account.renameDevice(deviceId, '  Work laptop ');
    expect((await accountItem.getValue())!.deviceName).toBe('Work laptop');
    const listed = await new SyncClient(serverUrl(), deviceToken).devices();
    const mine = listed.find((d) => d.id === deviceId)!;
    // The server holds a sealed blob; the name opens only with the account key.
    expect(JSON.stringify(mine)).not.toContain('Work laptop');
    expect(openDevices((await account.accountKey())!, listed).find((d) => d.id === deviceId)).toMatchObject({
      name: 'Work laptop',
      browser: 'firefox',
    });
    await expect(account.renameDevice(deviceId, '   ')).rejects.toThrow('1 to 64');
  });

  it('sets its own device details after signing up, logging in and recovering', async () => {
    const login = uniqueLogin();
    const first = new AccountManager('firefox');
    const recovery = await first.signup(creds(login));
    const names = async (account: AccountManager) => {
      const { key, client } = await account.requireUnlocked();
      return openDevices(key, await client.devices()).map((d) => `${d.name}/${d.browser}`);
    };
    expect(await names(first)).toEqual(['Test browser/firefox']);

    fakeBrowser.reset();
    const second = new AccountManager('chrome');
    await second.login({ ...creds(login), deviceName: 'Second one' });
    expect((await names(second)).sort()).toEqual(['Second one/chrome', 'Test browser/firefox']);

    fakeBrowser.reset();
    const third = new AccountManager('chrome');
    await third.recover({
      ...creds(login, 'a brand new passphrase'),
      deviceName: 'After recovery',
      recoveryKey: recovery,
    });
    // Recovery signed the other devices out, leaving only this one.
    expect(await names(third)).toEqual(['After recovery/chrome']);
  });

  it('starts a new device with nothing syncing', async () => {
    await new AccountManager('firefox').signup(creds(uniqueLogin()));
    expect(await collectionSettingsItem.getValue()).toEqual({ tabs: false, history: false, bookmarks: false });
  });

  it('signs out locally when another device revokes this one', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    await account.signup(creds(login));
    await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
    const { deviceId, deviceToken } = (await accountItem.getValue())!;
    // Revoke ourselves through the API, as another device's UI would.
    await new SyncClient(serverUrl(), deviceToken).revokeDevice(deviceId);

    const outcome = await new Syncer(account, 'firefox').syncAll();
    expect(outcome.error).toBe('This device was signed out');
    expect((await account.status()).state).toBe('signedOut');
    expect(await signOutNoticeItem.getValue()).toMatchObject({ reason: 'revoked' });
  });

  it("stays signed in when a proxy refuses the request or the server can't be reached", async () => {
    const account = new AccountManager('firefox');
    const onRevoked = vi.fn(async () => undefined);
    account.onRevoked = onRevoked;
    await account.signup(creds(uniqueLogin()));
    await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
    const syncer = new Syncer(account, 'firefox');

    // A proxy in front of the server (e.g. Cloudflare Access) answers 401 in its own words.
    const proxy = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response('<html>Sign in to continue</html>', { status: 401 }));
    try {
      expect((await syncer.syncAll()).error).toBeTruthy();
    } finally {
      proxy.mockRestore();
    }
    const offline = vi.spyOn(globalThis, 'fetch').mockRejectedValue(new TypeError('Failed to fetch'));
    try {
      expect(await syncer.syncAll()).toMatchObject({ offline: true });
    } finally {
      offline.mockRestore();
    }

    expect((await account.status()).state).toBe('unlocked');
    expect(await signOutNoticeItem.getValue()).toBeNull();
    expect(onRevoked).not.toHaveBeenCalled();
    expect((await syncer.syncAll()).error).toBeUndefined();
  });

  it('signs out when any request finds this device removed, once', async () => {
    const account = new AccountManager('firefox');
    const onRevoked = vi.fn(async () => undefined);
    account.onRevoked = onRevoked;
    await account.signup(creds(uniqueLogin()));
    const { client, account: state } = await account.requireUnlocked();
    await client.revokeDevice(state.deviceId);

    // What the settings page might be doing when it happens: several requests at once.
    const results = await Promise.allSettled([client.devices(), client.state(), client.usage()]);
    expect(results.every((r) => r.status === 'rejected')).toBe(true);
    await vi.waitFor(() => expect(onRevoked).toHaveBeenCalled());
    expect((await account.status()).state).toBe('signedOut');
    expect(onRevoked).toHaveBeenCalledTimes(1);
    expect(await signOutNoticeItem.getValue()).toMatchObject({ reason: 'revoked' });

    // Signing in again clears the notice.
    await account.signup(creds(uniqueLogin()));
    expect(await signOutNoticeItem.getValue()).toBeNull();
  });

  it('stays signed in after a wrong passphrase, which is also a 401', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    await account.signup(creds(login));
    await expect(account.deleteAccount(login, 'wrong passphrase')).rejects.toThrow('Wrong passphrase');
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect((await account.status()).state).toBe('unlocked');
    expect(await signOutNoticeItem.getValue()).toBeNull();
  });

  it('shows no notice for a sign-out started here', async () => {
    const account = new AccountManager('firefox');
    const onRevoked = vi.fn(async () => undefined);
    account.onRevoked = onRevoked;
    await account.signup(creds(uniqueLogin()));
    const { client, account: state } = await account.requireUnlocked();
    // Removed elsewhere just before; signing out here then gets a 401 for the revoke.
    await client.withToken(state.deviceToken).revokeDevice(state.deviceId);
    await account.logout();
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect((await account.status()).state).toBe('signedOut');
    expect(await signOutNoticeItem.getValue()).toBeNull();
    expect(onRevoked).not.toHaveBeenCalled();
  });

  it("doesn't bring back an account forgotten while a change was in flight", async () => {
    const account = new AccountManager('firefox');
    await account.signup(creds(uniqueLogin()));
    const { deviceToken } = (await accountItem.getValue())!;
    // The server signs this device out while the passphrase change is on its way.
    const realFetch = globalThis.fetch;
    const spy = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      if (input instanceof Request && input.url.endsWith('/v1/accounts/passphrase')) {
        await account.revoked(deviceToken);
      }
      return realFetch(input, init);
    });
    try {
      await account.changePassphrase(PASSPHRASE, 'another long passphrase here');
    } finally {
      spy.mockRestore();
    }
    expect(await accountItem.getValue()).toBeNull();
    expect((await account.status()).state).toBe('signedOut');
  });
});
