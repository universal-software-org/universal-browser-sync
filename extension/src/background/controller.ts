// Ties the background together: account state drives the push channel, push
// events drive syncs and command processing, and the device list drives the
// "Send to device" menu.
import { initCrypto } from '@/crypto';
import { isAndroid } from '@/lib/platform';
import { storage } from 'wxt/utils/storage';
import { browser } from 'wxt/browser';

import { type Command, type StateResponse, pushUrl } from '@/api/client';
import { isSyncableUrl } from '@/collections/tabs';
import { UNNAMED_DEVICE, openDevices } from '@/lib/device-meta';
import { coalesce } from '@/lib/coalesce';
import type { AnnouncedFiles } from '@/lib/file-handover';
import type { Handlers } from '@/lib/messages';
import {
  type DeviceInfo,
  accountItem,
  devicesItem,
  identityTagItem,
  receiveFilesItem,
  shareHistoryItem,
  waitingFilesItem,
} from '@/lib/page-state';
import {
  collectionSettingsItem,
  historyImportedItem,
  pendingFilesItem,
  saveAccountLimits,
  seenCommandsItem,
  sendQueueItem,
} from '@/lib/storage';
import { CommandProcessor, type OpenTabCommand, buildTabCommand } from '@/sync/commands';
import { SendQueue, sendOrQueue } from '@/sync/send-queue';
import { ShareHistory } from '@/sync/share-history';

import { AccountManager, type BrowserName, NotUnlockedError } from './account';
import { BrowseCache } from './browse';
import { FILE_NOTIFICATION_PREFIX, FileSharing } from './file-sharing';
import { PairingSession } from './pairing';
import { PushChannel, type PushHandlers } from './push';
import { checkServer } from './server';
import { Syncer } from './sync';
import { wipeLocalData } from './wipe';

type MenuContexts = NonNullable<Parameters<typeof browser.contextMenus.create>[0]['contexts']>;

const MENU_ROOT = 'ubs-send';
const NOTIFICATION_PREFIX = 'ubs-tab:';
const CHANGE_DEBOUNCE_MS = 1_000;
/**
 * After a lost connection, the catch-up sync waits up to this long, so a server
 * restart doesn't bring every browser back in the same second.
 */
const CATCH_UP_SPREAD_MS = 10_000;
const BADGE_TITLE = 'Universal Browser Sync';

export class Controller {
  readonly account: AccountManager;
  private readonly syncer: Syncer;
  private readonly sendQueue = new SendQueue(sendQueueItem);
  /** Decrypted bookmarks and history for the options page; memory only. */
  private readonly browse = new BrowseCache();
  private push: PushChannel | undefined;
  /** The OS screen is locked (Chromium only; Firefox `idle` never reports `'locked'`): keep push closed and skip background sync. */
  private screenLocked = false;
  /** Resolves once the initial `idle.queryState` check completes. */
  private idleReady: Promise<void> = Promise.resolve();
  private changeTimer: ReturnType<typeof setTimeout> | undefined;
  /** The push channel said anything may have changed. */
  private missedChanges = false;
  /** What this device sent and received. */
  private readonly history = new ShareHistory(shareHistoryItem, waitingFilesItem);
  /** Commands the push channel or the server's state brought, for the next run to handle without asking. */
  private listed: Command[] | undefined;
  /** There are more on the server than `listed` says. */
  private askForCommands = false;
  private readonly files: FileSharing;
  private readonly pairing: PairingSession;

  constructor(private readonly browserName: BrowserName) {
    this.account = new AccountManager(browserName);
    this.account.onRevoked = () => this.afterSignOut();
    // The same device in another cell: reconnect with the new token, and catch up.
    this.account.onMoved = async () => {
      await this.refreshPush();
      void this.syncer.syncAll();
    };
    this.account.tunnel = (token) => (this.push?.token === token ? this.push : undefined);
    this.syncer = new Syncer(this.account, browserName);
    this.files = new FileSharing(this.account, browserName, this.history, this.sendQueue, () => this.refreshDevices());
    this.pairing = new PairingSession(
      this.account,
      browserName,
      () => this.refreshDevices(),
      () => this.onUnlocked(),
    );
  }

  start(): void {
    void this.history
      .restore()
      .then(() => Promise.all([this.files.pruneOutbox(), this.files.pruneInbox()]))
      .catch((err: unknown) => console.warn('[ubs] could not restore waiting files', err));
    this.syncer.start({
      onState: async (state) => {
        await this.refreshDevices(state);
        this.hold(state.commands);
        void this.processCommands();
      },
      afterSync: (usedState) => this.afterSync(usedState),
      afterPartialSync: () => this.afterPartialSync(),
      pushConnected: () => this.push?.connected ?? false,
      paused: () => this.screenLocked,
    });
    // Mobile browsers have no context menus, and some no notifications.
    browser.contextMenus?.onClicked.addListener((info, tab) => void this.onMenuClick(info, tab));
    browser.notifications?.onClicked.addListener((id) => void this.onNotificationClick(id));
    this.watchPowerAndWindows();
    browser.permissions.onRemoved.addListener((removed) => void this.onPermissionsRemoved(removed.permissions ?? []));
    browser.permissions.onAdded.addListener(() => void this.refreshWatch());
    void this.refreshPush();
    void this.updateBadge();
    void devicesItem.getValue().then((d) => this.rebuildMenus(d));
  }

  /**
   * Revoking history or bookmarks in the browser's own settings turns that collection off;
   * revoking downloads turns receiving files off.
   */
  private async onPermissionsRemoved(names: string[]): Promise<void> {
    if (names.includes('downloads') && (await receiveFilesItem.getValue())) await this.files.setReceiveFiles(false);
    const current = await collectionSettingsItem.getValue();
    const next = {
      ...current,
      history: current.history && !names.includes('history'),
      bookmarks: current.bookmarks && !names.includes('bookmarks'),
    };
    if (next.history !== current.history || next.bookmarks !== current.bookmarks) {
      await collectionSettingsItem.setValue(next);
    }
    await this.refreshWatch();
    if (current.history && !next.history) await this.syncer.forgetHistory();
    if (current.bookmarks && !next.bookmarks) await this.syncer.forgetBookmarks();
  }

  /**
   * Sleep, lock and close are when a debounced change could be stranded, and wake is when the
   * push connection is probably dead. Browsers give no reliable "about to quit" event, so these are
   * best effort: a change made in the last few seconds can still wait for the next start.
   * Firefox for Android has neither `idle` nor `windows`; there the network and suspend events remain.
   */
  private watchPowerAndWindows(): void {
    const flush = () => void this.syncer.flush();
    if (browser.idle) {
      this.idleReady = isAndroid().then(async (android) => {
        // On Firefox for Android, re-registering `idle.onStateChanged` after event-page suspend
        // fires `"idle"` immediately and wakes the background every ~31 s in a loop; `onSuspend`
        // already flushes there.
        if (this.browserName === 'firefox' && android) return;
        let stateEventSeen = false;
        browser.idle.setDetectionInterval(60);
        browser.idle.onStateChanged.addListener((state) => {
          stateEventSeen = true;
          this.onIdleState(state);
        });
        if (browser.idle.queryState) {
          const state = await browser.idle.queryState(60).catch(() => 'active' as const);
          if (!stateEventSeen && state === 'locked') this.screenLocked = true;
        }
      });
    }
    browser.windows?.onRemoved.addListener(flush);
    // A browser that was frozen in the background (Android does this) comes back with a dead worker
    // or a dead push connection; a window taking focus is the one event it can be woken by. Without
    // this, a sent tab waits for the next alarm, up to five minutes.
    browser.windows?.onFocusChanged.addListener((windowId) => {
      if (windowId === browser.windows.WINDOW_ID_NONE || this.screenLocked) return;
      if (this.push && !this.push.usable) this.push.reconnectNow(true);
    });
    // The network coming back: don't wait out the push channel's retry delay. Not every
    // browser delivers this to a background worker; the retry timer and alarm still cover it.
    globalThis.addEventListener?.('online', () => {
      if (this.screenLocked) return;
      if (this.push) this.push.reconnectNow();
      else void this.syncer.syncAll();
    });
    browser.runtime.onSuspend?.addListener(flush);
  }

  private onIdleState(state: string): void {
    const wasLocked = this.screenLocked;
    this.screenLocked = state === 'locked';
    if (this.screenLocked) {
      clearTimeout(this.changeTimer);
      // Flush any last-second local edits over the open channel, then disconnect while locked.
      void this.syncer.flush().finally(() => {
        if (this.screenLocked) {
          this.push?.stop();
          this.push = undefined;
        }
      });
    } else if (wasLocked) {
      if (this.push) {
        if (this.push.usable) void this.syncer.syncAll();
        else this.push.reconnectNow(true);
      } else {
        this.syncer.waitForPush();
        void this.refreshPush();
      }
    } else if (state === 'active') {
      if (this.push && !this.push.usable) this.push.reconnectNow(true);
    } else {
      void this.syncer.flush();
    }
  }

  /** The toolbar icon says when sync is paused (locked) or the last sync failed. */
  private async updateBadge(): Promise<void> {
    try {
      const status = await this.account.status();
      let badge: { text: string; color: string; title: string } = { text: '', color: '#000000', title: BADGE_TITLE };
      if (status.state === 'locked') {
        badge = { text: '!', color: '#e08a00', title: `${BADGE_TITLE}: sync is locked. Click to unlock.` };
      } else if (status.state === 'unlocked' && status.lastSync?.error) {
        badge = { text: '!', color: '#c62828', title: `${BADGE_TITLE}: sync failed (${status.lastSync.error})` };
      }
      await browser.action.setBadgeText({ text: badge.text });
      await browser.action.setBadgeBackgroundColor({ color: badge.color });
      await browser.action.setTitle({ title: badge.title });
    } catch (err) {
      console.warn('[ubs] could not update the toolbar badge', err);
    }
  }

  handlers(): Handlers {
    return {
      getStatus: () => this.account.status(),
      signup: async (req) => {
        const recoveryKey = await this.account.signup(req);
        await this.onUnlocked();
        return { recoveryKey };
      },
      login: async (req) => {
        await this.account.login(req);
        if (req.replaceLocal) await wipeLocalData();
        await this.onUnlocked();
        return {};
      },
      unlock: async ({ passphrase }) => {
        await this.account.unlock(passphrase);
        await this.onUnlocked();
        return {};
      },
      lock: async () => {
        this.browse.clear();
        await this.account.lock();
        await this.refreshPush();
        await this.updateBadge();
        return {};
      },
      setStaySignedIn: async ({ enabled }) => {
        await this.account.setStaySignedIn(enabled);
        return {};
      },
      logout: async () => {
        this.browse.clear();
        await this.account.logout();
        await this.afterSignOut();
        return {};
      },
      // A full sync also processes commands (see afterSync).
      syncNow: () => this.syncer.syncAll(),
      checkServer: ({ serverUrl }) => checkServer(serverUrl),
      listDevices: async () => {
        await this.refreshDevices();
        return devicesItem.getValue();
      },
      renameDevice: async ({ deviceId, name }) => {
        // Renaming another device rewrites all its details from the device list: fetch it fresh,
        // or a stale copy could switch off receiving files it turned on meanwhile.
        await this.refreshDevices();
        await this.account.renameDevice(deviceId, name);
        await this.refreshDevices();
        // Other devices list this one by the name in its tabs snapshot.
        void this.syncer.syncAll();
        return {};
      },
      removeDevice: async ({ deviceId }) => {
        const { client } = await this.account.requireUnlocked();
        if ((await devicesItem.getValue()).some((d) => d.id === deviceId && d.current)) {
          throw new Error('Use "Sign out of this device" to remove this device');
        }
        await client.revokeDevice(deviceId);
        await this.refreshDevices();
        return {};
      },
      getSettings: () => collectionSettingsItem.getValue(),
      recover: async (req) => {
        await this.account.recover(req);
        await this.onUnlocked();
        return {};
      },
      getUsage: async () => {
        const { client } = await this.account.requireUnlocked();
        const usage = await client.usage();
        // The settings page shows denied collections from these.
        await saveAccountLimits(usage);
        return { usedBytes: usage.used_bytes, quotaBytes: usage.quota_bytes };
      },
      deleteAccount: async ({ confirmLogin, passphrase }) => {
        await this.account.deleteAccount(confirmLogin, passphrase);
        await this.afterSignOut();
        return {};
      },
      changePassphrase: async ({ current, next, signOutOthers }) => {
        await this.account.changePassphrase(current, next, signOutOthers);
        return {};
      },
      ...this.pairing.handlers(),
      setSettings: async ({ settings }) => {
        const previous = await collectionSettingsItem.getValue();
        await collectionSettingsItem.setValue(settings);
        await this.refreshWatch();
        // Turning history back on re-queues local history that changed meanwhile.
        if (settings.history && !previous.history) await historyImportedItem.setValue(0);
        if (!settings.history && previous.history) await this.syncer.forgetHistory();
        if (!settings.bookmarks && previous.bookmarks) await this.syncer.forgetBookmarks();
        void this.syncer.syncAll();
        return settings;
      },
      browseTabs: async () => {
        const { account, key, client } = await this.account.requireUnlocked();
        // The device list is fetched with the tabs, so a just-added device's tabs aren't hidden.
        const [view] = await Promise.all([this.browse.tabs(client, key), this.refreshDevices()]);
        // A removed device's last snapshot stays on the server until it expires; hide it once
        // the device list has been fetched (it always includes this device).
        const known = new Set((await devicesItem.getValue()).map((d) => d.id));
        const shown = (id: string) => id !== account.deviceId && (known.size === 0 || known.has(id));
        return { ...view, devices: view.devices.filter((d) => shown(d.deviceId)) };
      },
      browseBookmarks: async ({ refresh }) => {
        const { key, client } = await this.account.requireUnlocked();
        return this.browse.bookmarks(client, key, { refresh });
      },
      browseHistory: async ({ more, refresh }) => {
        const { key, client } = await this.account.requireUnlocked();
        return this.browse.history(client, key, { more, refresh });
      },
      sendTab: async ({ deviceId, url, title }) => {
        const { account, key, client } = await this.account.requireUnlocked();
        const { id, payload } = buildTabCommand(key, account, deviceId, { url, title });
        const outcome = await sendOrQueue(client, this.sendQueue, deviceId, payload);
        await this.history.add({
          id,
          commandId: id,
          direction: 'sent',
          kind: 'tab',
          title: title || url,
          url,
          deviceId,
          deviceName: await this.deviceName(deviceId),
          at: Date.now(),
          status: outcome,
        });
        return outcome === 'queued' ? { queued: true } : {};
      },
      ...this.files.handlers(),
    };
  }

  private async deviceName(deviceId: string): Promise<string> {
    return (await devicesItem.getValue()).find((d) => d.id === deviceId)?.name ?? UNNAMED_DEVICE;
  }

  /** Lists the files a page is about to put in the outbox to send (see `listenForHandovers`). */
  announceFiles(announced: AnnouncedFiles): Promise<void> {
    return this.files.announceFiles(announced);
  }

  /** Sends the announced files that reached the outbox, once their page let go; the rest never will. */
  handOverFiles(ids: string[], reason?: string): Promise<void> {
    return this.files.handOverFiles(ids, reason);
  }

  /** Saves the files sent to this device; runs take turns, like command processing. */
  receiveFiles(): Promise<void> {
    return this.files.receiveFiles();
  }

  private async onUnlocked(): Promise<void> {
    // Possibly another account now.
    this.browse.clear();
    await this.refreshPush();
    await this.updateBadge();
    void this.syncer.syncAll();
  }

  /**
   * Runs after every full sync: picks up device-list and key changes, and
   * commands. Revocation needs neither: the push channel says so at once, and
   * any request then fails with 401.
   */
  private async afterSync(usedState = false): Promise<void> {
    await this.updateBadge();
    if (!(await accountItem.getValue())) return this.afterSignOut();
    if (!usedState) {
      await this.refreshDevices();
      // The state would have brought them; without a push channel, this is how send-tab commands arrive.
      this.askForCommands = true;
      await this.processCommands();
    }
    await this.flushSendQueue();
    await this.files.resumeFileSends();
    await this.files.forgetSavedFiles().catch((err: unknown) => console.warn('[ubs] could not clear saved files', err));
  }

  /** Runs after a sync of only some collections: just what costs no request. */
  private async afterPartialSync(): Promise<void> {
    await this.updateBadge();
    if (!(await accountItem.getValue())) return this.afterSignOut();
    await this.flushSendQueue();
  }

  /** Delivers tabs that were sent while offline. */
  private async flushSendQueue(): Promise<void> {
    try {
      if ((await this.sendQueue.size()) === 0) return;
      const { client } = await this.account.requireUnlocked();
      await this.sendQueue.flush(client);
    } catch (err) {
      if (!(err instanceof NotUnlockedError)) console.error('[ubs] sending queued tabs failed', err);
    }
  }

  private async afterSignOut(): Promise<void> {
    this.browse.clear();
    this.pairing.endOffer();
    await this.refreshPush();
    await this.updateBadge();
    await this.rebuildMenus([]);
  }

  /** Connects the push channel while unlocked and the OS screen is not locked, and disconnects otherwise. */
  private async refreshPush(): Promise<void> {
    await this.idleReady;
    const status = await this.account.status();
    const account = await accountItem.getValue();
    if (status.state !== 'unlocked' || !account || this.screenLocked) {
      this.push?.stop();
      this.push = undefined;
      return;
    }
    await initCrypto(); // pushUrl reads the token's cell
    // A phone's battery is worth more than sent tabs arriving at once: there the background may sleep.
    // Chromium's stays up there too, as its connection alone keeps it awake.
    const stayAwake = this.browserName !== 'firefox' || !(await isAndroid());
    const watched = await this.syncer.watched();
    // Nothing may wait between here and the new channel, or two calls could each open one.
    if (this.screenLocked) return;
    const url = pushUrl(account.serverUrl, account.deviceToken);
    if (this.push?.url === url && this.push.token === account.deviceToken) return;
    this.push?.stop();
    const handlers: PushHandlers = {
      // The full sync also processes commands.
      onReady: ({ afterDrop, state }) => {
        if (state) void this.syncer.syncAll({ token: account.deviceToken, state });
        else if (!afterDrop) void this.syncer.syncAll();
        else
          setTimeout(() => {
            if (!this.screenLocked) void this.syncer.syncAll();
          }, Math.random() * CATCH_UP_SPREAD_MS);
      },
      onChanged: (collections) => {
        if (collections.length === 0) this.missedChanges = true;
        for (const c of collections) if (c !== 'tabs') this.syncer.offers.announced(c);
        this.syncChanged();
      },
      onRecords: (change) => {
        this.syncer.offers.add(change);
        this.syncChanged();
      },
      onCommand: (command) => {
        if (command) this.hold([command]);
        else this.askForCommands = true;
        void this.processCommands();
      },
      onFailed: () => this.syncer.pushFailed(),
      onRevoked: () => void this.account.revoked(account.deviceToken),
      onMoved: (cell) => void this.account.moved(account.deviceToken, cell),
    };
    const keepAwake = stayAwake ? () => void browser.runtime.getPlatformInfo() : undefined;
    this.push = new PushChannel(url, account.deviceToken, handlers, {
      keepAwake,
      known: () => identityTagItem.getValue(),
    });
    this.push.watch(watched);
    this.push.start();
  }

  /** Reads what other devices wrote, a moment later as more may follow. */
  private syncChanged(): void {
    clearTimeout(this.changeTimer);
    this.changeTimer = setTimeout(() => {
      if (this.screenLocked) return;
      const all = this.missedChanges;
      this.missedChanges = false;
      // A sync that ran meanwhile took the news it needed.
      const names = this.syncer.offers.names();
      if (all) void this.syncer.syncAll();
      else if (names.length > 0) void this.syncer.syncSome(names);
    }, CHANGE_DEBOUNCE_MS);
  }

  /** Tells the push channel which collections sync here, after that changed. */
  private async refreshWatch(): Promise<void> {
    this.push?.watch(await this.syncer.watched());
  }

  /**
   * Fetches and opens the tabs sent to this device. The push channel and the
   * periodic sync can ask at once: runs take turns, so two never read the same
   * commands before either marks them seen.
   */
  readonly processCommands = coalesce(() => this.processCommandsOnce());

  private async processCommandsOnce(): Promise<void> {
    try {
      const { account, key, client } = await this.account.requireUnlocked();
      const { listed, askForCommands } = this;
      // An earlier run took what this one was for.
      if (!listed && !askForCommands) return;
      this.listed = undefined;
      this.askForCommands = false;
      await new CommandProcessor({
        api: {
          sendCommand: (target, payload) => client.sendCommand(target, payload),
          commands: async () => (listed && !askForCommands ? listed : client.commands()),
          ackCommand: (id) => client.ackCommand(id),
        },
        key,
        deviceId: account.deviceId,
        seen: seenCommandsItem,
        openTab: (c) => this.openReceivedTab(c),
        receiveFile: async (_, sealed) => this.files.queueIncomingFile(sealed),
        // The same blob can be the one the first copy of this command is still waiting to save.
        dropReplayedFile: async (c) => this.files.dropUnusedBlob(client, c.blobId),
        sendReceipt: (c, status) => this.files.sendReceipt(c.senderDeviceId, c.id, status),
        onReceipt: (r) => this.history.applyReceipt(r.ref, r.senderDeviceId, r.status),
      }).process();
      void this.receiveFiles();
    } catch (err) {
      if (err instanceof NotUnlockedError) return;
      // The next run asks for whatever this one left on the server.
      this.askForCommands = true;
      console.error('[ubs] processing commands failed', err);
    }
  }

  /** Keeps commands for the next run, with those already waiting: a state answer can be older than a command that came by itself. */
  private hold(commands: Command[]): void {
    const waiting = this.listed ?? [];
    this.listed = [...waiting, ...commands.filter((c) => !waiting.some((w) => w.id === c.id))];
  }

  private async openReceivedTab(command: OpenTabCommand): Promise<void> {
    await this.history.add({
      id: command.id,
      direction: 'received',
      kind: 'tab',
      title: command.title,
      url: command.url,
      deviceId: command.senderDeviceId,
      deviceName: command.senderName,
      at: Date.now(),
      status: 'opened',
    });
    // Without notifications nothing would point at a background tab, so show it.
    if (!browser.notifications) {
      await browser.tabs.create({ url: command.url, active: true });
      return;
    }
    const tab = await browser.tabs.create({ url: command.url, active: false });
    await browser.notifications.create(`${NOTIFICATION_PREFIX}${tab.id}`, {
      type: 'basic',
      iconUrl: browser.runtime.getURL('/icon/128.png'),
      title: `Tab from ${command.senderName}`,
      message: command.title,
    });
  }

  private async onNotificationClick(id: string): Promise<void> {
    if (id.startsWith(FILE_NOTIFICATION_PREFIX)) {
      // Shows the file in its folder.
      browser.downloads?.show(Number(id.slice(FILE_NOTIFICATION_PREFIX.length)));
      await browser.notifications.clear(id);
      return;
    }
    if (!id.startsWith(NOTIFICATION_PREFIX)) return;
    const tabId = Number(id.slice(NOTIFICATION_PREFIX.length));
    const tab = await browser.tabs.update(tabId, { active: true }).catch(() => undefined);
    if (tab?.windowId !== undefined) await browser.windows?.update(tab.windowId, { focused: true });
    await browser.notifications.clear(id);
  }

  private async refreshDevices(state?: StateResponse): Promise<void> {
    try {
      const { key, client } = await this.account.requireUnlocked();
      const receivesFiles = await receiveFilesItem.getValue();
      const previous = await devicesItem.getValue();
      // Nothing new, unless there is something to repair.
      if (state && !state.identity && previous.find((d) => d.current)?.receivesFiles === receivesFiles) return;
      const { identity, identity_tag } = state?.identity ? state : await client.state();
      if (!identity) throw new Error('The server left out the device list');
      let tag: string | null = identity_tag;
      await this.account.refreshKeys(identity.account);
      let raw = identity.devices;
      // A device whose name upload failed repairs itself.
      if (raw.some((d) => d.current && !d.meta)) {
        await this.account.uploadOwnDeviceMeta();
        raw = await client.devices();
        tag = null;
      }
      let devices = openDevices(key, raw);
      // This device's files setting didn't reach the server (offline or locked): publish it again.
      const self = devices.find((d) => d.current);
      if (self && self.receivesFiles !== receivesFiles) {
        await this.account.uploadOwnDeviceMeta();
        devices = openDevices(key, await client.devices());
        tag = null;
      }
      await storage.setItems([
        { item: devicesItem, value: devices },
        { item: identityTagItem, value: tag },
      ]);
      if (JSON.stringify(previous) !== JSON.stringify(devices)) await this.rebuildMenus(devices);
    } catch (err) {
      if (!(err instanceof NotUnlockedError)) console.warn('[ubs] could not refresh devices', err);
    }
  }

  private async rebuildMenus(devices: DeviceInfo[]): Promise<void> {
    // Mobile browsers have no context menus; the popup sends tabs there.
    if (!browser.contextMenus) return;
    await browser.contextMenus.removeAll();
    const targets = devices.filter((d) => !d.current);
    if (targets.length === 0) return;
    // Firefox also offers the tab strip's context menu.
    const contexts: MenuContexts = this.browserName === 'firefox' ? ['page', 'link', 'tab'] : ['page', 'link'];
    const web = ['http://*/*', 'https://*/*'];
    browser.contextMenus.create({ id: MENU_ROOT, title: 'Send to device', contexts, documentUrlPatterns: web });
    for (const d of targets) {
      browser.contextMenus.create({
        id: `${MENU_ROOT}:${d.id}`,
        parentId: MENU_ROOT,
        title: d.name,
        contexts,
        documentUrlPatterns: web,
      });
    }
  }

  private async onMenuClick(info: Browser.contextMenus.OnClickData, tab?: Browser.tabs.Tab): Promise<void> {
    const id = String(info.menuItemId);
    if (!id.startsWith(`${MENU_ROOT}:`)) return;
    const url = info.linkUrl ?? tab?.url;
    const title = info.linkUrl ? (info.selectionText ?? info.linkUrl) : (tab?.title ?? url);
    if (!url || !isSyncableUrl(url)) return;
    try {
      await this.handlers().sendTab({
        type: 'sendTab',
        deviceId: id.slice(MENU_ROOT.length + 1),
        url,
        title: title ?? url,
      });
    } catch (err) {
      console.error('[ubs] send tab failed', err);
    }
  }
}
