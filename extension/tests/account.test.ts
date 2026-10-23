import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { SyncClient } from '@/api/client';
import { AccountManager } from '@/background/account';
import { Syncer } from '@/background/sync';
import { LoginKeys } from '@/crypto';
import { persistedKeyItem } from '@/lib/keystore';
import { accountItem, accountKeyItem, collectionSettingsItem } from '@/lib/storage';

import { FakeBookmarks } from './fake-bookmarks';
import { PASSPHRASE, addDevice, serverUrl, uniqueLogin } from './helpers';

function creds(login: string, passphrase = PASSPHRASE) {
  return { serverUrl: serverUrl(), login, passphrase, deviceName: 'Test browser' };
}

describe('AccountManager', () => {
  it('signs up, locks, unlocks and rejects a wrong passphrase', async () => {
    const account = new AccountManager('firefox');
    const recovery = await account.signup(creds(uniqueLogin()));
    expect(recovery).toMatch(/^([A-Z2-7]{4}-){12}[A-Z2-7]{4}$/);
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
    expect((await account.status())).toMatchObject({ staySignedIn: true });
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
    await expect(new AccountManager('chrome').login(creds(login, 'wrong'))).rejects.toThrow('Wrong login or passphrase');
  });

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

    await expect(account.deleteAccount('someone-else@example.com', PASSPHRASE)).rejects.toThrow('Type your login to confirm');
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

  it('refuses plain http for anything but localhost', async () => {
    const account = new AccountManager('firefox');
    await expect(account.signup({ ...creds(uniqueLogin()), serverUrl: 'http://sync.example.com' })).rejects.toThrow(
      /https/,
    );
  });

  it('refuses KDF parameters a server weakened', () => {
    expect(() => LoginKeys.derive('pw', new Uint8Array(16), 1024, 1, 1)).toThrow(/minimum/);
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
    expect(listed.find((d) => d.id === deviceId)?.name).toBe('Work laptop');
    await expect(account.renameDevice(deviceId, '   ')).rejects.toThrow('1 to 64');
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
  });
});
