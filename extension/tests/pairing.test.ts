import { describe, expect, it } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { SyncClient } from '@/api/client';
import { AccountManager } from '@/background/account';
import { ApprovalFlow, NewDeviceFlow } from '@/background/pairing';
import { LoginKeys, generateSalt } from '@/crypto';
import { fromBase64, toBase64 } from '@/lib/bytes';
import { openDevices } from '@/lib/device-meta';
import { accountItem } from '@/lib/storage';

import { FAST_KDF, PASSPHRASE, addDevice, serverUrl, signupDevice, uniqueLogin } from './helpers';

const creds = (login: string, passphrase = PASSPHRASE) => ({
  serverUrl: serverUrl(),
  login,
  passphrase,
  deviceName: 'Test browser',
});

describe('device pairing through the real server', () => {
  it('hands the account key to the new device once both show the same code', async () => {
    const existing = await signupDevice();
    const flow = await NewDeviceFlow.start(serverUrl(), { name: 'New laptop', browser: 'chrome' });
    expect(await flow.poll()).toEqual({ state: 'waiting' });

    const approval = await ApprovalFlow.join(existing.client, flow.code.toLowerCase());
    expect(approval.newDevice).toEqual({ name: 'New laptop', browser: 'chrome' });
    const joined = await flow.poll();
    expect(joined).toEqual({ state: 'joined', sas: approval.sas });

    await approval.approve(existing.key);
    const done = await flow.poll();
    if (done.state !== 'done') throw new Error(`expected done, got ${done.state}`);
    expect(done.accountKey.toBytes()).toEqual(existing.key.toBytes());
    expect(done.keys.login).toBe(existing.login);
    // The device authenticates with the token it made itself; the server only had its hash.
    const paired = new SyncClient(serverUrl(), done.session.device_token);
    expect((await paired.devices()).find((d) => d.current)).toBeDefined();
  });

  it('rejects malformed codes and a second approver', async () => {
    const existing = await signupDevice();
    const other = await addDevice(existing);
    await expect(ApprovalFlow.join(existing.client, 'not a code')).rejects.toThrow(/not a valid pairing code/);
    const flow = await NewDeviceFlow.start(serverUrl(), { name: 'n', browser: 'firefox' });
    await ApprovalFlow.join(existing.client, flow.code);
    await expect(ApprovalFlow.join(other.client, flow.code)).rejects.toMatchObject({ code: 'already_joined' });
  });

  it('signs the new device in through the account manager', async () => {
    const existing = await signupDevice();
    const flow = await NewDeviceFlow.start(serverUrl(), { name: 'n', browser: 'firefox' });
    const approval = await ApprovalFlow.join(existing.client, flow.code);
    await flow.poll();
    await approval.approve(existing.key);
    const done = await flow.poll();
    if (done.state !== 'done') throw new Error('expected done');

    const account = new AccountManager('firefox');
    await account.adoptPairedSession(serverUrl(), 'n', done.session, done.keys, done.accountKey);
    expect(await account.status()).toMatchObject({ state: 'unlocked', login: existing.login });
    // The paired device named itself once it held the account key.
    const { key, client } = await account.requireUnlocked();
    expect(openDevices(key, await client.devices()).find((d) => d.current)).toMatchObject({
      name: 'n',
      browser: 'firefox',
    });
    // Offline unlock then uses the account passphrase, which the pairing never needed.
    await account.lock();
    await account.unlock(PASSPHRASE);
    expect((await account.accountKey())!.toBytes()).toEqual(existing.key.toBytes());
  });
});

describe('recovery and passphrase changes', () => {
  it('recovers with the recovery key and sets a new passphrase', async () => {
    const login = uniqueLogin();
    const first = new AccountManager('firefox');
    const recoveryKey = await first.signup(creds(login));
    const originalKey = (await first.accountKey())!.toBytes();

    fakeBrowser.reset(); // a new browser, passphrase forgotten
    const recovered = new AccountManager('chrome');
    await expect(
      recovered.recover({ ...creds(login, 'new passphrase 123'), recoveryKey: 'AAAA-BBBB' }),
    ).rejects.toThrow(/not a valid recovery key/);
    await recovered.recover({ ...creds(login, 'new passphrase 123'), recoveryKey: recoveryKey.toLowerCase() });
    expect((await recovered.accountKey())!.toBytes()).toEqual(originalKey);

    fakeBrowser.reset();
    await expect(new AccountManager('chrome').login(creds(login))).rejects.toThrow('Wrong login or passphrase');
    await new AccountManager('chrome').login(creds(login, 'new passphrase 123'));
  });

  it('changes the passphrase, and other devices follow for offline unlock', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    await account.signup(creds(login));
    await expect(account.changePassphrase('wrong', 'another passphrase')).rejects.toThrow(
      'Current passphrase is wrong',
    );
    await account.changePassphrase(PASSPHRASE, 'another passphrase');
    await account.lock();
    await expect(account.unlock(PASSPHRASE)).rejects.toThrow('Wrong passphrase');
    await account.unlock('another passphrase');

    // Another device changes the passphrase through the API; this device's
    // local key material is now stale until it refreshes.
    const client = new SyncClient(serverUrl(), (await accountItem.getValue())!.deviceToken);
    const current = await client.me();
    const currentKeys = LoginKeys.derive(
      'another passphrase',
      fromBase64(current.salt),
      current.kdf.m_cost,
      current.kdf.t_cost,
      current.kdf.p_cost,
    );
    const salt = generateSalt();
    const nextKeys = LoginKeys.derive('third passphrase!', salt, FAST_KDF.m_cost, FAST_KDF.t_cost, FAST_KDF.p_cost);
    await client.changePassphrase(toBase64(currentKeys.authKey()), {
      salt: toBase64(salt),
      kdf: FAST_KDF,
      auth_key: toBase64(nextKeys.authKey()),
      wrapped_ak: toBase64(nextKeys.wrapAccountKey((await account.accountKey())!)),
    });
    await account.lock();
    await expect(account.unlock('third passphrase!')).rejects.toThrow('Wrong passphrase');

    await account.refreshKeys(await client.me());
    await account.unlock('third passphrase!');
  });
});
