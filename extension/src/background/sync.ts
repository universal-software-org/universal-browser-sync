// Decides when to sync and runs the engine over every enabled collection.
import { hasPermission } from '@/lib/optional-permissions';
import { browser } from 'wxt/browser';

import { ApiError, isNetworkError } from '@/api/client';
import { type BookmarkNode, BookmarksCollection, type BookmarksApi } from '@/collections/bookmarks';
import { EchoGuard, HistoryCollection, type HistoryApi, HistoryTracker } from '@/collections/history';
import { TabsCollection, type RawTab } from '@/collections/tabs';
import { type BookmarkStore, type HistoryStore, idbBookmarkStore, idbHistoryStore } from '@/lib/db';
import {
  type LastSync,
  accountItem,
  collectionSettingsItem,
  cursorsItem,
  historyImportedItem,
  lastSyncItem,
  lastTabsUploadItem,
  remoteTabsItem,
} from '@/lib/storage';
import { type Collection, SyncEngine, storageCursorStore } from '@/sync/engine';

import { type AccountManager, type BrowserName, NotUnlockedError } from './account';

const PERIODIC_ALARM = 'ubs-periodic-sync';
/** Being unreachable longer than this counts as a problem, not a blip. */
const OFFLINE_ERROR_AFTER_MS = 30 * 60_000;
const TAB_CHANGE_DEBOUNCE_MS = 5_000;
const HISTORY_CHANGE_DEBOUNCE_MS = 15_000;
const BOOKMARK_CHANGE_DEBOUNCE_MS = 5_000;

export class Syncer {
  private timer: ReturnType<typeof setTimeout> | undefined;
  private timerDue = Infinity;
  private afterSync: () => Promise<void> = async () => undefined;
  readonly historyGuard = new EchoGuard();
  private readonly historyTracker: HistoryTracker;

  constructor(
    private readonly account: AccountManager,
    private readonly browserName: BrowserName,
    private readonly historyStore: HistoryStore = idbHistoryStore,
    private readonly bookmarkStore: BookmarkStore = idbBookmarkStore,
  ) {
    this.historyTracker = new HistoryTracker(historyStore, this.historyGuard);
  }

  /** Registers alarms and browser event listeners. Call once at background startup.
   *  `afterSync` runs after every sync attempt, successful or not. */
  start(afterSync?: () => Promise<void>): void {
    if (afterSync) this.afterSync = afterSync;
    void browser.alarms.create(PERIODIC_ALARM, { periodInMinutes: 5 });
    browser.alarms.onAlarm.addListener((alarm) => {
      if (alarm.name === PERIODIC_ALARM) void this.syncAll();
    });

    const tabsChanged = () => this.schedule(TAB_CHANGE_DEBOUNCE_MS);
    browser.tabs.onCreated.addListener(tabsChanged);
    browser.tabs.onRemoved.addListener(tabsChanged);
    browser.tabs.onMoved.addListener(tabsChanged);
    browser.tabs.onAttached.addListener(tabsChanged);
    browser.tabs.onUpdated.addListener((_id, change) => {
      if (change.url !== undefined || change.title !== undefined || change.pinned !== undefined) tabsChanged();
    });

    // History and bookmarks are optional permissions, so their APIs may not exist
    // yet; listen once they do (now, or when the user grants them later).
    this.watchBookmarks();
    this.watchHistory();
    browser.permissions.onAdded.addListener(() => {
      this.watchBookmarks();
      this.watchHistory();
    });
    void this.syncAll();
  }

  private watching = { bookmarks: false, history: false };

  /** Bookmark changes are found by diffing the tree, so events only schedule a sync. */
  private watchBookmarks(): void {
    if (this.watching.bookmarks || !browser.bookmarks) return;
    this.watching.bookmarks = true;
    const changed = () => this.schedule(BOOKMARK_CHANGE_DEBOUNCE_MS);
    browser.bookmarks.onCreated.addListener(changed);
    browser.bookmarks.onRemoved.addListener(changed);
    browser.bookmarks.onChanged.addListener(changed);
    browser.bookmarks.onMoved.addListener(changed);
    browser.bookmarks.onChildrenReordered?.addListener(changed);
  }

  private watchHistory(): void {
    if (this.watching.history || !browser.history) return;
    this.watching.history = true;
    browser.history.onVisited.addListener((item) => void this.onHistoryChange(() => this.historyTracker.visited(item)));
    browser.history.onVisitRemoved.addListener(
      (removal) => void this.onHistoryChange(() => this.historyTracker.removed(removal)),
    );
  }

  private async onHistoryChange(record: () => Promise<boolean>): Promise<void> {
    if (!(await accountItem.getValue()) || !(await collectionSettingsItem.getValue()).history) return;
    if (await record()) this.schedule(HISTORY_CHANGE_DEBOUNCE_MS);
  }

  /** Runs a debounced sync now, if one is waiting. For moments the browser may be about to stop. */
  flush(): void {
    if (this.timer === undefined) return;
    clearTimeout(this.timer);
    this.timer = undefined;
    this.timerDue = Infinity;
    void this.syncAll();
  }

  /** Runs a sync after `ms`, unless one is already due sooner. */
  private schedule(ms: number): void {
    const due = Date.now() + ms;
    if (this.timer !== undefined && this.timerDue <= due) return;
    clearTimeout(this.timer);
    this.timerDue = due;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      this.timerDue = Infinity;
      void this.syncAll();
    }, ms);
  }

  /** Offline is expected now and then, so it is shown quietly until it has lasted a while. */
  private async unreachable(): Promise<LastSync> {
    const previous = await lastSyncItem.getValue();
    const since = previous?.offlineSince ?? Date.now();
    const outcome: LastSync = { at: previous?.at ?? 0, offline: true, offlineSince: since };
    if (Date.now() - since > OFFLINE_ERROR_AFTER_MS) outcome.error = "Can't reach the server";
    return outcome;
  }

  /** Syncs every collection. Never throws; the outcome is recorded as LastSync. */
  async syncAll(): Promise<LastSync> {
    const outcome = await this.syncCollections();
    await this.afterSync().catch((err: unknown) => console.warn('[ubs] after-sync hook failed', err));
    return outcome;
  }

  private historyApi(): HistoryApi {
    const firefox = this.browserName === 'firefox';
    return {
      getVisits: (d) => browser.history.getVisits(d),
      // Chrome rejects any property but `url` (and cannot backdate visits).
      addUrl: (d) => browser.history.addUrl(firefox ? d : { url: d.url }),
      deleteUrl: (d) => browser.history.deleteUrl(d),
    };
  }

  private bookmarksApi(): BookmarksApi {
    const firefox = this.browserName === 'firefox';
    return {
      getTree: () => browser.bookmarks.getTree() as Promise<BookmarkNode[]>,
      getChildren: (id) => browser.bookmarks.getChildren(id) as Promise<BookmarkNode[]>,
      // Chrome has no separators and rejects the `type` property.
      create: ({ type, ...rest }) =>
        // `type` is Firefox-only, so WXT's (Chrome-derived) types lack it.
        browser.bookmarks.create(
          (firefox && type ? { ...rest, type } : rest) as Parameters<typeof browser.bookmarks.create>[0],
        ) as Promise<BookmarkNode>,
      update: (id, changes) => browser.bookmarks.update(id, changes),
      move: (id, destination) => browser.bookmarks.move(id, destination),
      remove: (id) => browser.bookmarks.remove(id),
      removeTree: (id) => browser.bookmarks.removeTree(id),
    };
  }

  private async syncCollections(): Promise<LastSync> {
    let outcome: LastSync;
    const freeLater: Array<{ free(): void }> = [];
    try {
      const { account, key, client } = await this.account.requireUnlocked();
      const settings = await collectionSettingsItem.getValue();
      const engine = new SyncEngine(client, key, storageCursorStore(cursorsItem));
      const collections: Collection[] = [];
      if (settings.tabs) {
        collections.push(
          new TabsCollection({
            deviceId: account.deviceId,
            deviceName: account.deviceName,
            browser: this.browserName,
            readTabs: () => browser.tabs.query({}) as Promise<RawTab[]>,
            remoteTabs: remoteTabsItem,
            lastUpload: lastTabsUploadItem,
          }),
        );
      }
      if (settings.history && (await hasPermission('history'))) {
        if (!(await historyImportedItem.getValue())) {
          await this.historyTracker.importExisting((q) => browser.history.search(q));
          await historyImportedItem.setValue(true);
        }
        const historyKeys = key.collection('history');
        freeLater.push(historyKeys);
        collections.push(
          new HistoryCollection({
            history: this.historyApi(),
            store: this.historyStore,
            recordId: (url) => historyKeys.recordId(url),
            guard: this.historyGuard,
            canSetVisitTime: this.browserName === 'firefox',
          }),
        );
      }
      if (settings.bookmarks && (await hasPermission('bookmarks'))) {
        collections.push(
          new BookmarksCollection({
            api: this.bookmarksApi(),
            store: this.bookmarkStore,
            flavor: this.browserName === 'firefox' ? 'firefox' : 'chrome',
          }),
        );
      }
      // One failing collection must not stop the others (e.g. history blocking bookmarks).
      let failure: unknown;
      for (const c of collections) {
        try {
          await engine.sync(c);
        } catch (err) {
          if (err instanceof ApiError && err.status === 401) throw err;
          if (err instanceof Error && !(err instanceof ApiError)) err.message = `${c.name}: ${err.message}`;
          console.error('[ubs] collection sync failed', c.name, err);
          failure ??= err;
        }
      }
      if (failure) throw failure;
      outcome = { at: Date.now() };
      // Large first uploads are split across syncs.
      if (settings.history && (await this.historyStore.countDirty()) > 0) this.schedule(2_000);
    } catch (err) {
      if (err instanceof NotUnlockedError) return (await lastSyncItem.getValue()) ?? { at: 0 };
      if (err instanceof ApiError && err.status === 401) {
        // This device was revoked from another device (or the account deleted).
        await this.account.forget();
        return { at: Date.now(), error: 'This device was signed out' };
      }
      if (isNetworkError(err)) {
        outcome = await this.unreachable();
      } else {
        console.error('[ubs] sync failed', err);
        outcome = { at: Date.now(), error: err instanceof Error ? err.message : String(err) };
      }
    } finally {
      freeLater.forEach((k) => k.free());
    }
    await lastSyncItem.setValue(outcome);
    return outcome;
  }
}
