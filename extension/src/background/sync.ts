// Decides when to sync and runs the engine over every enabled collection.
import { browser } from 'wxt/browser';

import { ApiError } from '@/api/client';
import { TabsCollection, type RawTab } from '@/collections/tabs';
import { type LastSync, cursorsItem, lastSyncItem, lastTabsUploadItem, remoteTabsItem } from '@/lib/storage';
import { type Collection, SyncEngine, storageCursorStore } from '@/sync/engine';

import { type AccountManager, type BrowserName, NotUnlockedError } from './account';

const PERIODIC_ALARM = 'ubs-periodic-sync';
const TAB_CHANGE_DEBOUNCE_MS = 5_000;

export class Syncer {
  private tabTimer: ReturnType<typeof setTimeout> | undefined;
  private afterSync: () => Promise<void> = async () => undefined;

  constructor(
    private readonly account: AccountManager,
    private readonly browserName: BrowserName,
  ) {}

  /** Registers alarms and browser event listeners. Call once at background startup.
   *  `afterSync` runs after every sync attempt, successful or not. */
  start(afterSync?: () => Promise<void>): void {
    if (afterSync) this.afterSync = afterSync;
    void browser.alarms.create(PERIODIC_ALARM, { periodInMinutes: 5 });
    browser.alarms.onAlarm.addListener((alarm) => {
      if (alarm.name === PERIODIC_ALARM) void this.syncAll();
    });

    const tabsChanged = () => this.scheduleTabsSync();
    browser.tabs.onCreated.addListener(tabsChanged);
    browser.tabs.onRemoved.addListener(tabsChanged);
    browser.tabs.onMoved.addListener(tabsChanged);
    browser.tabs.onAttached.addListener(tabsChanged);
    browser.tabs.onUpdated.addListener((_id, change) => {
      if (change.url !== undefined || change.title !== undefined || change.pinned !== undefined) tabsChanged();
    });
    void this.syncAll();
  }

  private scheduleTabsSync(): void {
    clearTimeout(this.tabTimer);
    this.tabTimer = setTimeout(() => void this.syncAll(), TAB_CHANGE_DEBOUNCE_MS);
  }

  /** Syncs every collection. Never throws; the outcome is recorded as LastSync. */
  async syncAll(): Promise<LastSync> {
    const outcome = await this.syncCollections();
    await this.afterSync().catch((err: unknown) => console.warn('[ubs] after-sync hook failed', err));
    return outcome;
  }

  private async syncCollections(): Promise<LastSync> {
    let outcome: LastSync;
    try {
      const { account, key, client } = await this.account.requireUnlocked();
      const engine = new SyncEngine(client, key, storageCursorStore(cursorsItem));
      const collections: Collection[] = [
        new TabsCollection({
          deviceId: account.deviceId,
          deviceName: account.deviceName,
          browser: this.browserName,
          readTabs: () => browser.tabs.query({}) as Promise<RawTab[]>,
          remoteTabs: remoteTabsItem,
          lastUpload: lastTabsUploadItem,
        }),
      ];
      for (const c of collections) await engine.sync(c);
      outcome = { at: Date.now() };
    } catch (err) {
      if (err instanceof NotUnlockedError) return (await lastSyncItem.getValue()) ?? { at: 0 };
      if (err instanceof ApiError && err.status === 401) {
        // This device was revoked from another device (or the account deleted).
        await this.account.forget();
        return { at: Date.now(), error: 'This device was signed out' };
      }
      console.error('[ubs] sync failed', err);
      outcome = { at: Date.now(), error: err instanceof Error ? err.message : String(err) };
    }
    await lastSyncItem.setValue(outcome);
    return outcome;
  }
}
