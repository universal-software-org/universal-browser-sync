import { describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { AccountManager } from '@/background/account';
import { Syncer } from '@/background/sync';
import { collectionSettingsItem } from '@/lib/storage';
import { accountLimitsItem } from '@/lib/page-state';

import { PASSPHRASE, serverUrl, setLimits, uniqueLogin } from './helpers';

async function signedIn() {
  // The fake browser matches nothing for `windowType`, so stand in one open tab.
  vi.spyOn(fakeBrowser.tabs, 'query').mockResolvedValue([
    { windowId: 1, index: 0, url: 'https://a.example/', pinned: false, incognito: false },
  ] as never);
  const login = uniqueLogin();
  const account = new AccountManager('firefox');
  await account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Test browser' });
  await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
  const { client } = await account.requireUnlocked();
  return { login, client, syncer: new Syncer(account, 'firefox') };
}

describe('account limits', () => {
  it('leave a denied collection alone, without a sync error', async () => {
    const { login, client, syncer } = await signedIn();
    await setLimits(login, { denied_collections: ['tabs'], retention_days: 365 });

    expect((await syncer.syncAll()).error).toBeUndefined();
    expect((await client.getRecords('tabs', {})).records).toHaveLength(0);
    expect(await accountLimitsItem.getValue()).toMatchObject({ deniedCollections: ['tabs'], retentionDays: 365 });

    // Allowed again: once the cached limits are due for a refresh, tabs sync.
    await setLimits(login, { denied_collections: null });
    await accountLimitsItem.setValue({ ...(await accountLimitsItem.getValue()), fetchedAt: 0 });
    expect((await syncer.syncAll()).error).toBeUndefined();
    expect((await client.getRecords('tabs', {})).records).toHaveLength(1);
  });

  it('refetch limits that changed under a sync, and leave the collection alone after', async () => {
    const { login, client, syncer } = await signedIn();
    // Denied after this device fetched its limits: its first upload is refused, quietly.
    await accountLimitsItem.setValue({
      deniedCollections: [],
      retentionDays: 90,
      maxFileBytes: 0,
      fetchedAt: Date.now(),
    });
    await setLimits(login, { denied_collections: ['tabs'] });
    expect((await syncer.syncSome(['tabs'], { uploadFirst: true })).error).toBeUndefined();
    expect((await accountLimitsItem.getValue()).fetchedAt).toBe(0);
    // The next sync fetches the new limits and leaves tabs alone.
    expect((await syncer.syncAll()).error).toBeUndefined();
    expect((await accountLimitsItem.getValue()).deniedCollections).toEqual(['tabs']);
    expect((await client.getRecords('tabs', {})).records).toHaveLength(0);
  });
});
