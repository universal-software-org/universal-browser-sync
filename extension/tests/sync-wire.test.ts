import { fakeBrowser } from 'wxt/testing/fake-browser';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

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

/** Takes away the browser events the fake browser doesn't implement, all optional in the code. */
function withoutUnimplementedEvents() {
  const fake = fakeBrowser as unknown as Record<string, unknown>;
  const tabs = fakeBrowser.tabs as unknown as Record<string, unknown>;
  const saved = { bookmarks: fake.bookmarks, history: fake.history };
  const savedTabs = { onMoved: tabs.onMoved, onAttached: tabs.onAttached };
  for (const name of Object.keys(saved)) delete fake[name];
  for (const name of Object.keys(savedTabs)) delete tabs[name];
  vi.spyOn(fakeBrowser.permissions.onAdded, 'addListener').mockImplementation(() => undefined);
  return {
    restore() {
      Object.assign(fake, saved);
      Object.assign(tabs, savedTabs);
    },
  };
}

/** An empty account's `/v1/state`. */
function serverState(epoch: string): StateResponse {
  return {
    collections: [],
    identity_tag: '',
    epoch,
    commands: [],
    usage: { used_bytes: 0, quota_bytes: 1, denied_collections: [], retention_days: 90, max_file_bytes: 0 },
  };
}

const oneTab = (title: string) => [
  { windowId: 1, index: 0, url: 'https://a.example/', title, pinned: false, incognito: false },
];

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

  it.each([
    ['without /v1/state', () => Promise.reject(new ApiError(404, 'not_found', 'Not found'))],
    ['of version 0.2, whose state has no usage', () => Promise.resolve({ collections: [], devices: [], epoch: 'e' })],
  ])('stops at a server %s, says that it is out of date, and goes on once it is updated', async (_, old) => {
    const device = await signupDevice();
    fakeBrowser.tabs.query = vi.fn().mockResolvedValue(oneTab('A'));
    let updated = false;
    const state = vi.fn(async () => (updated ? serverState('epoch-1') : old()));
    const uploadRecords = vi.fn().mockResolvedValue({ modified: 1 });
    const onState = vi.fn().mockResolvedValue(undefined);
    const syncer = stubSyncer({ state, uploadRecords }, device.key, device.deviceId);
    Object.assign(syncer as unknown as Record<string, unknown>, { onState });

    // Nor does a change made here go up by itself.
    for (const sync of [() => syncer.syncAll(), () => syncer.syncSome(['tabs'], { uploadFirst: true })]) {
      expect((await sync()).error).toMatch(/server is out of date/);
      expect(await updateNoticeItem.getValue()).toBe('server');
    }
    expect(onState).not.toHaveBeenCalled();
    expect(uploadRecords).not.toHaveBeenCalled();

    updated = true;
    expect((await syncer.syncAll()).error).toBeUndefined();
    expect(await updateNoticeItem.getValue()).toBeNull();
    expect(onState).toHaveBeenCalledTimes(1);
    expect(uploadRecords).toHaveBeenCalledTimes(1);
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
    const state = vi.fn().mockImplementation(async (): Promise<StateResponse> => serverState(epoch));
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

describe('requests a sync leaves out', () => {
  beforeEach(async () => {
    fakeBrowser.reset();
    await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
    await accountItem.setValue(null);
  });
  afterEach(() => vi.useRealTimers());

  it('keys and devices are not asked for again after a collection fails', async () => {
    const device = await signupDevice();
    fakeBrowser.tabs.query = vi.fn().mockResolvedValue(oneTab('A'));
    const uploadRecords = vi.fn().mockRejectedValue(new ApiError(507, 'server_full', 'full'));
    const afterSync = vi.fn().mockResolvedValue(undefined);
    const syncer = stubSyncer({ state: async () => serverState('e'), uploadRecords }, device.key, device.deviceId);
    Object.assign(syncer as unknown as Record<string, unknown>, { afterSync });
    expect((await syncer.syncAll()).error).toBeTruthy();
    expect(uploadRecords).toHaveBeenCalledOnce();
    expect(afterSync).toHaveBeenCalledWith(true);
  });

  it('a page whose title keeps changing uploads a few times an hour, and a new page within seconds', async () => {
    const device = await signupDevice();
    let title = 'A';
    fakeBrowser.tabs.query = vi.fn().mockImplementation(async () => oneTab(title));
    const uploadRecords = vi.fn().mockResolvedValue({ modified: 1 });
    const client = { state: async () => serverState('e'), usage: async () => serverState('e').usage, uploadRecords };
    const syncer = stubSyncer(client, device.key, device.deviceId);
    const updated: Array<(id: number, change: object) => void> = [];
    vi.spyOn(fakeBrowser.tabs.onUpdated, 'addListener').mockImplementation((fn) => void updated.push(fn as never));
    const absent = withoutUnimplementedEvents();
    // Encryption and storage take real time, which the fake clock doesn't wait for.
    const { setTimeout: realTimeout } = globalThis;
    const settle = () => new Promise((resolve) => realTimeout(resolve, 100));
    vi.useFakeTimers();
    try {
      syncer.start({});
      await syncer.syncAll();
      await vi.advanceTimersByTimeAsync(5 * 60_000);
      await settle();
      uploadRecords.mockClear();
      for (let second = 0; second < 3600; second += 10) {
        title = `A (${second})`;
        updated.forEach((fn) => fn(1, { title }));
        await vi.advanceTimersByTimeAsync(10_000);
      }
      await settle();
      expect(uploadRecords.mock.calls.length).toBeGreaterThan(0);
      expect(uploadRecords.mock.calls.length).toBeLessThanOrEqual(6);
      uploadRecords.mockClear();
      title = 'B';
      updated.forEach((fn) => fn(1, { url: 'https://b.example/' }));
      await vi.advanceTimersByTimeAsync(6_000);
      await settle();
      expect(uploadRecords).toHaveBeenCalledOnce();
    } finally {
      absent.restore();
    }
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
