import { fakeBrowser } from 'wxt/testing/fake-browser';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import { ApiError, type StateResponse } from '@/api/client';
import type { AccountManager } from '@/background/account';
import { Syncer } from '@/background/sync';
import { accountItem, accountLimitsItem, lastSyncItem, updateNoticeItem } from '@/lib/page-state';
import { collectionSettingsItem, cursorsItem, lastTabsUploadItem, tabsEpochItem } from '@/lib/storage';

import { browserProfile } from './bookmark-profile';
import { addDevice, signupDevice } from './helpers';

function stubSyncer(client: Record<string, unknown>, key: unknown, deviceId = 'dev-1') {
  const account = {
    requireUnlocked: async () => ({
      account: {
        serverUrl: 'https://sync.example',
        login: 'a@example.com',
        accountId: 'acc-1',
        deviceId,
        deviceName: 'Dev',
        deviceToken: 'c1.tok',
        salt: '',
        kdf: { alg: 'argon2id', m_cost: 65536, t_cost: 3, p_cost: 1 },
        wrappedAk: '',
      },
      key,
      client,
    }),
  } as unknown as AccountManager;
  return new Syncer(account, 'chrome');
}

describe('Syncer wire optimizations and update notices', () => {
  beforeEach(async () => {
    fakeBrowser.reset();
    await accountLimitsItem.setValue({
      deniedCollections: [],
      retentionDays: 90,
      maxFileBytes: 0,
      fetchedAt: Date.now(),
    });
    await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
    await accountItem.setValue(null);
  });

  it('falls back to GET /v1/collections on 404 from /v1/state and sets server update notice, then clears on success', async () => {
    const device = await signupDevice();
    fakeBrowser.tabs.query = vi.fn().mockResolvedValue([]);
    let supportState = false;
    const collections = vi.fn().mockResolvedValue([]);
    const state = vi.fn().mockImplementation(async (): Promise<StateResponse> => {
      if (!supportState) throw new ApiError(404, 'not_found', 'Not found');
      return {
        collections: [],
        account: {
          login: 'a@example.com',
          salt: '',
          kdf: { alg: 'argon2id', m_cost: 65536, t_cost: 3, p_cost: 1 },
          wrapped_ak: '',
        },
        devices: [],
        epoch: 'epoch-1',
      };
    });
    const onState = vi.fn().mockResolvedValue(undefined);
    const afterSync = vi.fn().mockResolvedValue(undefined);
    const syncer = stubSyncer({ state, collections }, device.key, device.deviceId);
    Object.assign(syncer as unknown as Record<string, unknown>, { onState, afterSync });
    await syncer.syncAll();

    expect(collections).toHaveBeenCalled();
    expect(await updateNoticeItem.getValue()).toBe('server');
    expect(afterSync).toHaveBeenLastCalledWith(false);

    // Once the server upgrades to support /v1/state, the notice clears and onState runs.
    supportState = true;
    await syncer.syncAll();
    expect(await updateNoticeItem.getValue()).toBeNull();
    expect(onState).toHaveBeenCalledTimes(1);
    expect(afterSync).toHaveBeenLastCalledWith(true);
  });

  it('sets client update notice and error on HTTP 426 client_too_old', async () => {
    const device = await signupDevice();
    const state = vi.fn().mockRejectedValue(new ApiError(426, 'client_too_old', 'Upgrade required'));
    const syncer = stubSyncer({ state }, device.key, device.deviceId);
    const outcome = await syncer.syncAll();

    expect(outcome.error).toMatch(/Update the extension/i);
    expect((await lastSyncItem.getValue())?.error).toMatch(/Update the extension/i);
    expect(await updateNoticeItem.getValue()).toBe('client');
  });

  it('clears lastTabsUpload when /v1/state epoch changes (fresh and upgraded installs) without looping', async () => {
    const device = await signupDevice();
    fakeBrowser.tabs.query = vi.fn().mockResolvedValue([]);
    let epoch = 'epoch-1';
    const state = vi.fn().mockImplementation(
      async (): Promise<StateResponse> => ({
        collections: [],
        account: {
          login: 'a@example.com',
          salt: '',
          kdf: { alg: 'argon2id', m_cost: 65536, t_cost: 3, p_cost: 1 },
          wrapped_ak: '',
        },
        devices: [],
        epoch,
      }),
    );
    const syncer = stubSyncer({ state }, device.key, device.deviceId);

    // Upgraded install: had old cursors.tabs.epoch = 'epoch-0', no tabsEpochItem yet.
    await cursorsItem.setValue({ tabs: { since: 10, lastModified: 10, complete: true, epoch: 'epoch-0' } });
    await lastTabsUploadItem.setValue('digest-before');
    await syncer.syncAll();
    expect(await lastTabsUploadItem.getValue()).toBeNull();
    expect(await tabsEpochItem.getValue()).toBe('epoch-1');

    // Same epoch on next sync: must NOT clear lastTabsUpload again.
    await lastTabsUploadItem.setValue('digest-after');
    await syncer.syncAll();
    expect(await lastTabsUploadItem.getValue()).toBe('digest-after');

    // Backup restore changes epoch to 'epoch-2': must clear lastTabsUpload and save 'epoch-2'.
    epoch = 'epoch-2';
    await syncer.syncAll();
    expect(await lastTabsUploadItem.getValue()).toBeNull();
    expect(await tabsEpochItem.getValue()).toBe('epoch-2');
  });
});

describe('BookmarksCollection interrupted upload followed by local deletion', () => {
  it('uploads a tombstone instead of resurrecting a bookmark deleted after a stopped upload', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const A = browserProfile(a, 'firefox', 'a-stop');
    const B = browserProfile(b, 'chrome', 'b-stop');

    const created = await A.bookmarks.create({
      parentId: A.bookmarks.root('toolbar'),
      title: 'Gone',
      url: 'https://gone.example/',
    });
    // Stop A right after uploading (before putMirror records the upload).
    A.stopAfter(0);
    await expect(A.sync()).rejects.toThrow('the browser stopped the extension');

    // User deletes the bookmark locally before the next sync.
    await A.bookmarks.remove(created.id);
    A.stopAfter(Number.POSITIVE_INFINITY);
    await A.sync();
    await B.sync();

    expect(A.bookmarks.find((n) => n.url === 'https://gone.example/')).toBeUndefined();
    expect(B.bookmarks.find((n) => n.url === 'https://gone.example/')).toBeUndefined();
  });
});
