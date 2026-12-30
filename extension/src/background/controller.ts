// Ties the background together: account state drives the push channel, push
// events drive syncs and command processing, and the device list drives the
// "Send to device" menu.
import { initCrypto } from '@/crypto';
import { isAndroid } from '@/lib/platform';
import { storage } from 'wxt/utils/storage';
import { browser } from 'wxt/browser';

import { ApiError, type Command, type StateResponse, isNetworkError, pushUrl } from '@/api/client';
import { isSyncableUrl } from '@/collections/tabs';
import { UNNAMED_DEVICE, openDevices } from '@/lib/device-meta';
import { coalesce } from '@/lib/coalesce';
import {
  outboxEntry,
  pruneInbox,
  pruneOutbox,
  removeFromOutbox,
  removeInboxFile,
  saveUploadState,
  uploadState,
} from '@/lib/file-store';
import type { AnnouncedFiles } from '@/lib/file-handover';
import type { Handlers } from '@/lib/messages';
import {
  type DeviceInfo,
  type ShareEntry,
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
import { accountItem, devicesItem, identityTagItem } from '@/lib/page-state';
import {
  CommandProcessor,
  type FileCommand,
  type OpenTabCommand,
  type ReceiptStatus,
  buildReceipt,
  buildTabCommand,
} from '@/sync/commands';
import { dropBlob, isPassing } from '@/sync/chunk-transfer';
import { FileReceiver, sendFile } from '@/sync/files';
import { SendQueue, sendOrQueue } from '@/sync/send-queue';
import { CANCELLABLE_STATUSES, isActive } from '@/lib/share-status';
import { ShareHistory } from '@/sync/share-history';

import { AccountManager, type BrowserName, NotUnlockedError } from './account';
import { BrowseCache } from './browse';
import { JoinFlow, OfferFlow } from './pairing';
import { PushChannel, type PushHandlers } from './push';
import { canDownload, saveReceivedFile } from './downloads';
import { showSharedPage } from './pages';
import { checkServer } from './server';
import { Syncer } from './sync';
import { wipeLocalData } from './wipe';

type MenuContexts = NonNullable<Parameters<typeof browser.contextMenus.create>[0]['contexts']>;

const MENU_ROOT = 'ubs-send';
const NOTIFICATION_PREFIX = 'ubs-tab:';
const FILE_NOTIFICATION_PREFIX = 'ubs-file:';
const CHANGE_DEBOUNCE_MS = 1_000;
/** A received file saved from the page keeps its inbox copy this long, in case Firefox is still reading it. */
const SAVED_FILE_KEPT_MS = 10 * 60 * 1000;
/** Tries a send cut off for passing reasons gets to carry on by itself before it waits for Retry. */
const MAX_FILE_SEND_TRIES = 5;
/** How long a page may take between putting files in the outbox and asking for them to be sent. */
const OUTBOX_HANDOVER_MS = 10 * 60 * 1000;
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
  /** Files being sent, one after another. */
  private uploads: Promise<void> = Promise.resolve();
  /** Sends cancelled while `uploadFiles` may be at them: it stops, and leaves their history alone. */
  private readonly cancelled = new Set<string>();
  /** What this device sent and received. */
  private readonly history = new ShareHistory(shareHistoryItem, waitingFilesItem);
  /** Commands the push channel or the server's state brought, for the next run to handle without asking. */
  private listed: Command[] | undefined;
  /** There are more on the server than `listed` says. */
  private askForCommands = false;
  private offer: OfferFlow | undefined;
  private joining:
    | { flow: JoinFlow; serverUrl: string; deviceName: string; replaceLocal: boolean; accepted: boolean }
    | undefined;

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
  }

  start(): void {
    void this.history
      .restore()
      .then(() => Promise.all([this.pruneOutbox(), this.pruneInbox()]))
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
    if (names.includes('downloads') && (await receiveFilesItem.getValue())) await this.setReceiveFiles(false);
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
      offerStart: async () => {
        const { account, client } = await this.account.requireUnlocked();
        this.endOffer();
        const meta = { login: account.login, name: account.deviceName, browser: this.browserName };
        this.offer = await OfferFlow.start(client, account.serverUrl, meta);
        return { code: this.offer.code, link: this.offer.link, expires: this.offer.expires };
      },
      offerPoll: async () => {
        if (!this.offer) return { state: 'none' };
        const progress = await this.offer.poll();
        if (progress.state === 'gone') this.endOffer();
        if (progress.state !== 'joined') return { state: progress.state };
        return { state: 'joined', deviceName: progress.device?.name ?? UNNAMED_DEVICE };
      },
      offerConfirm: async ({ sas, replaces }) => {
        const offer = this.offer;
        if (!offer) return { state: 'cancelled' };
        const { key } = await this.account.requireUnlocked();
        const result = await offer.confirm(sas, key, replaces);
        if (result.state === 'wrong') return result;
        this.endOffer();
        if (result.state === 'cancelled') return result;
        void this.refreshDevices();
        return { state: 'added', deviceName: offer.device?.name ?? UNNAMED_DEVICE };
      },
      offerCancel: async () => {
        const offer = this.offer;
        this.endOffer();
        await offer?.cancel();
        return {};
      },
      joinStart: async ({ serverUrl, code, deviceName, replaceLocal }) => {
        this.endJoin();
        const flow = await JoinFlow.join(serverUrl, code, { name: deviceName, browser: this.browserName });
        this.joining = { flow, serverUrl, deviceName, replaceLocal: replaceLocal === true, accepted: false };
        return { login: flow.offer.login, deviceName: flow.offer.name };
      },
      joinAccept: async () => {
        if (!this.joining) throw new Error('No pairing in progress');
        this.joining.accepted = true;
        return {};
      },
      joinPoll: async () => {
        const pending = this.joining;
        if (!pending?.accepted) return { state: 'none' };
        let progress;
        try {
          progress = await pending.flow.poll();
        } catch (err) {
          if (!(err instanceof ApiError && err.status === 404)) throw err;
          this.endJoin();
          return { state: 'gone' };
        }
        if (progress.state !== 'done') {
          const sas = pending.flow.sas;
          return sas ? { state: progress.state, sas } : progress;
        }
        this.endJoin();
        await this.account.adoptPairedSession(
          pending.serverUrl,
          pending.deviceName,
          progress.session,
          progress.keys,
          progress.accountKey,
        );
        if (pending.replaceLocal) await wipeLocalData();
        await this.onUnlocked();
        return { state: 'done' };
      },
      joinCancel: async () => {
        this.endJoin();
        return {};
      },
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
      setReceiveFiles: async ({ enabled }) => {
        await this.setReceiveFiles(enabled);
        return {};
      },
      sendFiles: async ({ deviceId, fileIds }) => {
        await this.account.requireUnlocked();
        const device = await this.fileTarget(deviceId);
        const entries = await Promise.all(fileIds.map((id) => outboxEntry(id)));
        const queued: string[] = [];
        for (const e of entries) {
          if (!e) continue;
          queued.push(e.id);
          await this.history.add({
            id: e.id,
            direction: 'sent',
            kind: 'file',
            title: e.name,
            size: e.file.size,
            mime: e.type,
            deviceId,
            deviceName: device.name,
            at: Date.now(),
            status: 'waiting',
            sentBytes: 0,
          });
        }
        // Kept running after the page that asked closes; the history says how it goes.
        this.uploads = this.uploads.then(() => this.uploadFiles(queued));
        return {};
      },
      clearShareHistory: async () => {
        const removed = await this.history.remove(isActive);
        // A failed send keeps its file in the outbox for a retry, and maybe its unfinished blob on
        // the server; those go too. A blob left (locked, offline) expires within the hour.
        const failed = removed.filter((e) => e.status === 'failed').map((e) => e.id);
        const client = await this.account.requireUnlocked().then(
          (u) => u.client,
          () => undefined,
        );
        for (const id of failed) {
          const upload = await uploadState(id);
          if (upload && client) await dropBlob(client, upload.blobId);
        }
        await removeFromOutbox(failed);
        return {};
      },
      fileSaved: async ({ id }) => {
        const entry = await this.history.find(id);
        if (entry?.direction !== 'received' || entry.chunks === undefined) return {};
        // The inbox copy stays until the next clean-up (`forgetSavedFiles`): Firefox may still be reading it.
        await this.history.update(id, { status: 'saved' });
        await this.sendReceipt(entry.deviceId, id, 'saved').catch((err: unknown) =>
          console.warn('[ubs] could not send a receipt', err),
        );
        return {};
      },
      cancelFileSend: async ({ id }) => {
        const entry = await this.history.find(id);
        if (entry?.direction !== 'sent' || entry.kind !== 'file' || !CANCELLABLE_STATUSES.includes(entry.status))
          return {};
        // First, so an upload under way neither carries on nor reports failing when its blob goes.
        if (entry.status === 'waiting' || entry.status === 'sending') this.cancelled.add(id);
        const blobId = entry.blobId ?? (await uploadState(id))?.blobId;
        if (blobId) {
          try {
            const { client } = await this.account.requireUnlocked();
            await client.deleteBlob(blobId);
          } catch (err) {
            // Gone already: fetched by the other device (its receipt is on the way), or expired.
            if (!(err instanceof ApiError && err.status === 404)) {
              this.cancelled.delete(id);
              throw err;
            }
          }
        }
        await removeFromOutbox([id]);
        await this.history.update(id, { status: 'cancelled', error: undefined, tries: undefined });
        return {};
      },
      discardReceivedFile: async ({ id }) => {
        const entry = await this.history.find(id);
        if (entry?.direction !== 'received' || entry.chunks === undefined) return {};
        await removeInboxFile(id);
        await this.history.remove((e) => e.id !== id);
        return {};
      },
    };
  }

  /** Saves the setting and tells the other devices, so they offer this one (or stop). */
  private async setReceiveFiles(enabled: boolean): Promise<void> {
    await receiveFilesItem.setValue(enabled);
    try {
      await this.account.uploadOwnDeviceMeta();
      await this.refreshDevices();
    } catch (err) {
      // Locked or offline: the next device refresh repairs what was published.
      if (!(err instanceof NotUnlockedError)) console.warn('[ubs] could not publish the files setting', err);
    }
    // Files that arrived meanwhile are saved, or refused if it was turned off.
    void this.receiveFiles();
  }

  private async deviceName(deviceId: string): Promise<string> {
    return (await devicesItem.getValue()).find((d) => d.id === deviceId)?.name ?? UNNAMED_DEVICE;
  }

  /** Tells `to` what became of command `ref` it sent, now or once the server can be reached. */
  private async sendReceipt(to: string, ref: string, status: ReceiptStatus): Promise<void> {
    if (!to) return;
    const { account, key, client } = await this.account.requireUnlocked();
    await sendOrQueue(client, this.sendQueue, to, buildReceipt(key, account, to, ref, status));
  }

  /** Received files saved from the page a while ago: their inbox copies go. */
  private async forgetSavedFiles(): Promise<void> {
    const before = Date.now() - SAVED_FILE_KEPT_MS;
    const done = (await this.history.list()).filter(
      (e) => e.chunks !== undefined && e.status === 'saved' && e.changed < before,
    );
    for (const e of done) {
      await removeInboxFile(e.id);
      await this.history.update(e.id, { chunks: undefined });
    }
  }

  /**
   * Files in the outbox nothing will send: their history went with the browser, or the page that
   * chose them closed before handing them over. The newest are left for a page still handing over.
   */
  private async pruneOutbox(): Promise<void> {
    const listed = new Set((await this.history.list()).map((e) => e.id));
    await pruneOutbox(Date.now() - OUTBOX_HANDOVER_MS, (id) => listed.has(id));
  }

  /**
   * Decrypted inbox chunks no longer referenced by any waiting file (e.g. a download paused offline
   * whose command later expired or couldn't be opened). Only runs while no pending files are queued,
   * since pending commands are sealed and their IDs aren't readable while locked.
   */
  private async pruneInbox(): Promise<void> {
    if ((await pendingFilesItem.getValue()).length > 0) return;
    const kept = new Set((await this.history.list()).filter((e) => e.chunks !== undefined).map((e) => e.id));
    await pruneInbox((id) => kept.has(id));
  }

  private async uploadFiles(ids: string[]): Promise<void> {
    for (const id of ids) {
      const transfer = await this.history.find(id);
      // Asked twice (a sync's resume and a Retry): the first run sent it. Or cancelled meanwhile.
      if (transfer && transfer.status !== 'waiting') {
        this.cancelled.delete(id);
        continue;
      }
      const entry = await outboxEntry(id);
      if (!transfer || !entry) {
        await this.history.update(id, { status: 'failed', error: 'The file is gone; choose it again', noFile: true });
        continue;
      }
      await this.history.update(id, { status: 'sending', sentBytes: 0, error: undefined });
      try {
        const { account, key, client } = await this.account.requireUnlocked();
        const sender = { deviceId: account.deviceId, deviceName: account.deviceName };
        const file = { blob: entry.file, name: entry.name, type: entry.type };
        // Each chunk's progress write is also an extension API call, which keeps Chrome's
        // service worker alive through a long upload.
        // A send tried before carries on where it got to.
        const commandId = await sendFile(client, key, sender, transfer.deviceId, file, {
          resume: await uploadState(id),
          saveState: (state) => {
            if (this.cancelled.has(id)) throw new Error('Cancelled');
            return saveUploadState(id, state);
          },
          onProgress: (sentBytes) => this.history.update(id, { sentBytes }),
        });
        const blobId = (await uploadState(id))?.blobId;
        await removeFromOutbox([id]);
        if (this.cancelled.delete(id)) {
          // Cancelled while its command went: the file goes, and the other device drops the command.
          if (blobId) await dropBlob(client, blobId);
          continue;
        }
        await this.history.update(id, {
          status: 'sent',
          sentBytes: entry.file.size,
          commandId,
          blobId,
          tries: undefined,
        });
      } catch (err) {
        if (this.cancelled.delete(id)) continue;
        const error = await this.uploadError(err);
        const tries = (transfer.tries ?? 0) + 1;
        // Offline, locked or the server failing: carried on after a later sync (`resumeFileSends`).
        const later = (err instanceof NotUnlockedError || isPassing(err)) && tries < MAX_FILE_SEND_TRIES;
        await this.history.update(
          id,
          later ? { status: 'queued', error, tries } : { status: 'failed', error, tries: undefined },
        );
      }
    }
  }

  /** The device `deviceId`, if files can go to it. */
  private async fileTarget(deviceId: string): Promise<DeviceInfo> {
    const device = (await devicesItem.getValue()).find((d) => d.id === deviceId && !d.current);
    if (!device?.receivesFiles) throw new Error(`${device?.name ?? 'That device'} doesn’t accept files`);
    return device;
  }

  /** Lists the files a page is about to put in the outbox to send (see `listenForHandovers`). */
  async announceFiles({ deviceId, files }: AnnouncedFiles): Promise<void> {
    await this.account.requireUnlocked();
    const device = await this.fileTarget(deviceId);
    const added: string[] = [];
    try {
      for (const f of files) {
        await this.history.add({
          id: f.id,
          direction: 'sent',
          kind: 'file',
          title: f.name,
          size: f.size,
          mime: f.type,
          deviceId,
          deviceName: device.name,
          at: Date.now(),
          status: 'waiting',
          sentBytes: 0,
        });
        added.push(f.id);
      }
    } catch (err) {
      for (const id of added) {
        await this.history
          .update(id, { status: 'failed', error: 'Not enough storage space to queue this file', noFile: true })
          .catch(() => undefined);
      }
      const name = err instanceof Error ? err.name : (err as { name?: unknown } | null)?.name;
      if (name === 'QuotaExceededError' || name === 'NS_ERROR_DOM_QUOTA_REACHED') {
        throw new Error('Not enough storage space to queue this file');
      }
      throw err;
    }
  }

  /** Sends the announced files that reached the outbox, once their page let go; the rest never will. */
  async handOverFiles(ids: string[], reason?: string): Promise<void> {
    const queued: string[] = [];
    for (const id of ids) {
      if (await outboxEntry(id)) queued.push(id);
      else {
        const error = reason ?? 'The page closed before it was handed over; choose it again';
        await this.history.update(id, { status: 'failed', error, noFile: true });
      }
    }
    // Kept running after the page closes; the history says how it goes.
    if (queued.length > 0) this.uploads = this.uploads.then(() => this.uploadFiles(queued));
  }

  /** Carries on the sends queued after failing for passing reasons, now that a sync got through. */
  private async resumeFileSends(): Promise<void> {
    const queued = (await this.history.list())
      .filter((e) => e.direction === 'sent' && e.kind === 'file' && e.status === 'queued')
      .map((e) => e.id);
    if (queued.length === 0) return;
    for (const id of queued) await this.history.update(id, { status: 'waiting' });
    this.uploads = this.uploads.then(() => this.uploadFiles(queued));
  }

  /** What to tell the user about a failed upload. */
  private async uploadError(err: unknown): Promise<string> {
    if (err instanceof NotUnlockedError) return 'Sync is locked';
    if (isNetworkError(err)) return 'Couldn’t reach the server';
    if (err instanceof ApiError && (err.code === 'file_too_large' || err.code === 'quota_exceeded')) {
      // The limits changed under us, most likely: show the current ones.
      try {
        const { client } = await this.account.requireUnlocked();
        await saveAccountLimits(await client.usage());
      } catch {
        // Shown with the old limits until the next sync.
      }
      return err.code === 'file_too_large'
        ? 'Larger than this account allows'
        : 'Not enough storage left on the server';
    }
    if (err instanceof ApiError && err.code === 'server_full') return 'The server is out of storage space';
    if (err instanceof ApiError && err.status === 404) return 'That device is no longer in the account';
    return err instanceof Error ? err.message : String(err);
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
    await this.resumeFileSends();
    await this.forgetSavedFiles().catch((err: unknown) => console.warn('[ubs] could not clear saved files', err));
  }

  /** Saves the files sent to this device; runs take turns, like command processing. */
  readonly receiveFiles = coalesce(() => this.receiveFilesOnce());

  private async receiveFilesOnce(): Promise<void> {
    try {
      if ((await pendingFilesItem.getValue()).length === 0) return;
      await (await this.fileReceiver()).process();
    } catch (err) {
      if (!(err instanceof NotUnlockedError)) console.error('[ubs] receiving files failed', err);
    }
  }

  private async fileReceiver(): Promise<FileReceiver> {
    const { account, key, client } = await this.account.requireUnlocked();
    return new FileReceiver({
      api: client,
      key,
      deviceId: account.deviceId,
      pending: pendingFilesItem,
      enabled: () => receiveFilesItem.getValue(),
      save: (command, chunks) => this.saveReceivedFile(command, chunks),
      keepalive: () => browser.runtime.getPlatformInfo(),
      outcome: async (command, status) => {
        // Saved and kept files were listed when saved.
        if (status === 'refused' || status === 'failed') {
          await this.history.add(receivedFile(command, status === 'refused' ? 'refused' : 'unsaved'));
        }
        await this.sendReceipt(command.senderDeviceId, command.id, status);
      },
    });
  }

  /** Saves to Downloads where the extension can, and otherwise keeps the file for the user to save from Shared. */
  private async saveReceivedFile(command: FileCommand, chunks: number): Promise<void | 'kept'> {
    let downloadId: number | undefined;
    if (canDownload() && !(this.browserName === 'firefox' && (await isAndroid()))) {
      // Desktop and Chromium Android can save to Downloads; Firefox for Android hangs on `downloads.download`.
      downloadId = await saveReceivedFile(command, chunks).catch((err: unknown) => {
        console.warn('[ubs] could not save a received file, keeping it to save from Shared', err);
        return undefined;
      });
    }
    if (downloadId === undefined) {
      await this.history.add({ ...receivedFile(command, 'received'), chunks });
      // The file is safely kept by now; failing to show it mustn't count as failing to save it.
      await showSharedPage().catch((err: unknown) => console.warn('[ubs] could not show received files', err));
      return 'kept';
    }
    await this.history.add({ ...receivedFile(command, 'saved'), downloadId });
    await browser.notifications
      ?.create(`${FILE_NOTIFICATION_PREFIX}${downloadId}`, {
        type: 'basic',
        iconUrl: browser.runtime.getURL('/icon/128.png'),
        title: `File from ${command.senderName}`,
        message: `${command.name} is in your Downloads folder.`,
      })
      .catch(() => undefined);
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
    this.endOffer();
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
        receiveFile: async (_, sealed) => (await this.fileReceiver()).add(sealed),
        dropReplayedFile: async (c) => {
          // The same blob can be the one the first copy of this command is still waiting to save.
          if (!(await (await this.fileReceiver()).holds(c.blobId))) await dropBlob(client, c.blobId);
        },
        sendReceipt: (c, status) => this.sendReceipt(c.senderDeviceId, c.id, status),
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

  private endOffer(): void {
    this.offer?.dispose();
    this.offer = undefined;
  }

  private endJoin(): void {
    this.joining?.flow.dispose();
    this.joining = undefined;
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

/** The history entry of a file received from another device. */
function receivedFile(command: FileCommand, status: ShareEntry['status']): Omit<ShareEntry, 'changed'> {
  return {
    id: command.id,
    direction: 'received',
    kind: 'file',
    title: command.name,
    size: command.size,
    mime: command.mime,
    deviceId: command.senderDeviceId,
    deviceName: command.senderName,
    at: Date.now(),
    status,
  };
}
