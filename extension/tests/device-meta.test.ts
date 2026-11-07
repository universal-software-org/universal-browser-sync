import { describe, expect, it } from 'vitest';

import { AccountManager } from '@/background/account';
import { Controller } from '@/background/controller';
import { AccountKey, PairingCode } from '@/crypto';
import { UNNAMED_DEVICE, openDevices, sealDeviceMeta } from '@/lib/device-meta';
import { openOfferMeta, openPairingMeta, sealPairingMeta } from '@/lib/pairing-meta';
import { accountItem, devicesItem, receiveFilesItem } from '@/lib/page-state';

import { PASSPHRASE, addDevice, serverUrl, signupDevice, uniqueLogin } from './helpers';

const device = (id: string, meta?: string) => ({ id, meta, last_seen: 1, current: false });

describe('device details', () => {
  it('opens under the account key, bound to the device ID', () => {
    const key = AccountKey.generate();
    const sealed = sealDeviceMeta(key, 'dev-1', { name: 'Work laptop', browser: 'firefox' });
    expect(openDevices(key, [device('dev-1', sealed)])[0]).toMatchObject({ name: 'Work laptop', browser: 'firefox' });
    // The server moving one device's blob to another must not rename it.
    expect(openDevices(key, [device('dev-2', sealed)])[0]).toMatchObject({ name: UNNAMED_DEVICE, browser: null });
    // Another account's key cannot read it.
    expect(openDevices(AccountKey.generate(), [device('dev-1', sealed)])[0]!.name).toBe(UNNAMED_DEVICE);
  });

  it('shows a device that has not set its details as unnamed', () => {
    const key = AccountKey.generate();
    expect(openDevices(key, [device('x'), device('y', null as unknown as string)]).map((d) => d.name)).toEqual([
      UNNAMED_DEVICE,
      UNNAMED_DEVICE,
    ]);
  });

  it('keeps the server from reading names, and sizes from showing their length', () => {
    const key = AccountKey.generate();
    const short = sealDeviceMeta(key, 'd', { name: 'A', browser: 'chrome' });
    const long = sealDeviceMeta(key, 'd', { name: 'A very long and personal device name', browser: 'chrome' });
    expect(atob(short)).not.toContain('chrome');
    expect(short.length).toBe(long.length);
  });

  it('repairs a device whose details are missing or unreadable', async () => {
    const account = new AccountManager('firefox');
    await account.signup({
      serverUrl: serverUrl(),
      login: uniqueLogin(),
      passphrase: 'correct horse battery staple',
      deviceName: 'Mine',
    });
    const { account: state, key, client } = await account.requireUnlocked();
    // Something unreadable (here: sealed under another account's key) replaces the details.
    await client.setDeviceMeta(
      state.deviceId,
      sealDeviceMeta(AccountKey.generate(), state.deviceId, { name: 'x', browser: 'other' }),
    );
    expect(openDevices(key, await client.devices())[0]!.name).toBe(UNNAMED_DEVICE);

    await account.uploadOwnDeviceMeta();
    expect(openDevices(key, await client.devices())[0]).toMatchObject({ name: 'Mine', browser: 'firefox' });
    expect((await accountItem.getValue())!.deviceName).toBe('Mine');
  });

  it('says whether a device accepts files, without showing it in the size', () => {
    const key = AccountKey.generate();
    const on = sealDeviceMeta(key, 'd', { name: 'Laptop', browser: 'chrome', files: true });
    const off = sealDeviceMeta(key, 'd', { name: 'Laptop', browser: 'chrome' });
    expect(openDevices(key, [device('d', on)])[0]!.receivesFiles).toBe(true);
    expect(openDevices(key, [device('d', off)])[0]!.receivesFiles).toBe(false);
    expect(on.length).toBe(off.length);
  });

  it('publishes this device’s files setting, and keeps another device’s when renaming it', async () => {
    const account = new AccountManager('firefox');
    await account.signup({ serverUrl: serverUrl(), login: uniqueLogin(), passphrase: PASSPHRASE, deviceName: 'Mine' });
    const { account: state, key, client } = await account.requireUnlocked();
    await receiveFilesItem.setValue(true);
    await account.uploadOwnDeviceMeta();
    expect(openDevices(key, await client.devices())[0]!.receivesFiles).toBe(true);

    const other = await addDevice({ login: state.login });
    await client.setDeviceMeta(
      other.deviceId,
      sealDeviceMeta(key, other.deviceId, { name: 'Phone', browser: 'chrome', files: true }),
    );
    await devicesItem.setValue(openDevices(key, await client.devices()));
    await account.renameDevice(other.deviceId, 'Old phone');
    expect(openDevices(key, await client.devices()).find((d) => d.id === other.deviceId)).toMatchObject({
      name: 'Old phone',
      browser: 'chrome',
      receivesFiles: true,
    });
  });

  it('keeps another device’s files setting when renaming it from a stale device list', async () => {
    const controller = new Controller('chrome');
    await controller.account.signup({
      serverUrl: serverUrl(),
      login: uniqueLogin(),
      passphrase: PASSPHRASE,
      deviceName: 'Mine',
    });
    const { account: state, key, client } = await controller.account.requireUnlocked();
    const other = await addDevice({ login: state.login });
    await client.setDeviceMeta(
      other.deviceId,
      sealDeviceMeta(key, other.deviceId, { name: 'Phone', browser: 'firefox', files: false }),
    );
    await devicesItem.setValue(openDevices(key, await client.devices()));
    // The phone turns receiving on after this device last fetched the list.
    await client.setDeviceMeta(
      other.deviceId,
      sealDeviceMeta(key, other.deviceId, { name: 'Phone', browser: 'firefox', files: true }),
    );
    await controller.handlers().renameDevice({ type: 'renameDevice', deviceId: other.deviceId, name: 'Old phone' });
    expect(openDevices(key, await client.devices()).find((d) => d.id === other.deviceId)).toMatchObject({
      name: 'Old phone',
      receivesFiles: true,
    });
  });

  it('lists another login of the same account as unnamed until it names itself', async () => {
    const first = await signupDevice();
    const second = await addDevice(first); // raw login: never sets details
    const listed = openDevices(first.key, await first.client.devices());
    expect(listed.find((d) => d.id === second.deviceId)!.name).toBe(UNNAMED_DEVICE);
  });
});

describe('pairing details', () => {
  it('open only with the code the server never sees, for the side that sealed them', () => {
    const code = new PairingCode('CHAN');
    const sealed = sealPairingMeta(code, true, { name: 'New phone', browser: 'chrome' });
    expect(openPairingMeta(PairingCode.parse(code.toString()), sealed)).toEqual({
      name: 'New phone',
      browser: 'chrome',
    });
    expect(openPairingMeta(new PairingCode('CHAN'), sealed)).toBeNull();
    expect(openPairingMeta(code, null)).toBeNull();
    expect(openPairingMeta(code, 'AAAA')).toBeNull();
    // The offering device's details carry the login, and can't stand in for the joiner's.
    const offer = sealPairingMeta(code, false, { login: 'me@example.com', name: 'Desktop', browser: 'firefox' });
    expect(openOfferMeta(code, offer)).toEqual({ login: 'me@example.com', name: 'Desktop', browser: 'firefox' });
    expect(openPairingMeta(code, offer)).toBeNull();
    expect(openOfferMeta(code, sealed)).toBeNull();
  });
});
