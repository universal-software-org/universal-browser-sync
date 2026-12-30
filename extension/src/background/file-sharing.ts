// File sharing orchestration: outbox/inbox lifecycle, resumable uploads, cancellation,
// downloads/keeping in Shared, and receipts.
import { browser } from 'wxt/browser';

import { ApiError, type SyncClient, isNetworkError } from '@/api/client';
import { coalesce } from '@/lib/coalesce';
import type { AnnouncedFiles } from '@/lib/file-handover';
import {
  isQuotaError,
  outboxEntry,
  pruneInbox,
  pruneOutbox,
  removeFromOutbox,
  removeInboxFile,
  saveUploadState,
  uploadState,
} from '@/lib/file-store';
import type { Handlers } from '@/lib/messages';
import { type DeviceInfo, type ShareEntry, devicesItem, receiveFilesItem } from '@/lib/page-state';
import { isAndroid } from '@/lib/platform';
import { CANCELLABLE_STATUSES, isActive } from '@/lib/share-status';
import { pendingFilesItem, saveAccountLimits } from '@/lib/storage';
import { dropBlob, isPassing } from '@/sync/chunk-transfer';
import { type FileCommand, type ReceiptStatus, buildReceipt } from '@/sync/commands';
import { FileReceiver, sendFile } from '@/sync/files';
import { type SendQueue, sendOrQueue } from '@/sync/send-queue';
import type { ShareHistory } from '@/sync/share-history';

import { type AccountManager, type BrowserName, NotUnlockedError } from './account';
import { canDownload, saveReceivedFile } from './downloads';
import { showSharedPage } from './pages';

export const FILE_NOTIFICATION_PREFIX = 'ubs-file:';

/** A received file saved from the page keeps its inbox copy this long, in case Firefox is still reading it. */
const SAVED_FILE_KEPT_MS = 10 * 60 * 1000;
/** Tries a send cut off for passing reasons gets to carry on by itself before it waits for Retry. */
const MAX_FILE_SEND_TRIES = 5;
/** How long a page may take between putting files in the outbox and asking for them to be sent. */
const OUTBOX_HANDOVER_MS = 10 * 60 * 1000;

export type FileSharingHandlers = Pick<
  Handlers,
  'setReceiveFiles' | 'sendFiles' | 'clearShareHistory' | 'fileSaved' | 'cancelFileSend' | 'discardReceivedFile'
>;

export class FileSharing {
  /** Files being sent, one after another. */
  uploads: Promise<void> = Promise.resolve();
  /** Sends cancelled while `uploadFiles` may be at them: it stops, and leaves their history alone. */
  private readonly cancelled = new Set<string>();

  /** Saves the files sent to this device; runs take turns, like command processing. */
  readonly receiveFiles = coalesce(() => this.receiveFilesOnce());

  constructor(
    private readonly account: AccountManager,
    private readonly browserName: BrowserName,
    private readonly history: ShareHistory,
    private readonly sendQueue: SendQueue,
    private readonly refreshDevices: () => Promise<void>,
  ) {}

  handlers(): FileSharingHandlers {
    return {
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
  async setReceiveFiles(enabled: boolean): Promise<void> {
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

  /** Received files saved from the page a while ago: their inbox copies go. */
  async forgetSavedFiles(): Promise<void> {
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
  async pruneOutbox(): Promise<void> {
    const listed = new Set((await this.history.list()).map((e) => e.id));
    await pruneOutbox(Date.now() - OUTBOX_HANDOVER_MS, (id) => listed.has(id));
  }

  /**
   * Decrypted inbox chunks no longer referenced by any waiting file (e.g. a download paused offline
   * whose command later expired or couldn't be opened). Only runs while no pending files are queued,
   * since pending commands are sealed and their IDs aren't readable while locked.
   */
  async pruneInbox(): Promise<void> {
    if ((await pendingFilesItem.getValue()).length > 0) return;
    const kept = new Set((await this.history.list()).filter((e) => e.chunks !== undefined).map((e) => e.id));
    await pruneInbox((id) => kept.has(id));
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
      if (isQuotaError(err)) {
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
  async resumeFileSends(): Promise<void> {
    const queued = (await this.history.list())
      .filter((e) => e.direction === 'sent' && e.kind === 'file' && e.status === 'queued')
      .map((e) => e.id);
    if (queued.length === 0) return;
    for (const id of queued) await this.history.update(id, { status: 'waiting' });
    this.uploads = this.uploads.then(() => this.uploadFiles(queued));
  }

  /** Tells `to` what became of command `ref` it sent, now or once the server can be reached. */
  async sendReceipt(to: string, ref: string, status: ReceiptStatus): Promise<void> {
    if (!to) return;
    const { account, key, client } = await this.account.requireUnlocked();
    await sendOrQueue(client, this.sendQueue, to, buildReceipt(key, account, to, ref, status));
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

  /** Queues a sealed file command for `receiveFiles` to download. */
  async queueIncomingFile(sealed: Uint8Array): Promise<void> {
    await (await this.fileReceiver()).add(sealed);
  }

  /** Drops a blob whose file command was not queued on this device. */
  async dropUnusedBlob(client: SyncClient, blobId: string): Promise<void> {
    if (!(await (await this.fileReceiver()).holds(blobId))) await dropBlob(client, blobId);
  }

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
