// Files sent between the account's devices.
//
// The sender seals the file in 1 MiB chunks under a new key (`FileKey`), uploads them as a blob
// the server binds to the target device, then sends the target a command naming the blob and
// carrying the key, sealed to the target like any command. The target saves the sealed command
// in `pendingFilesItem` (see `FileReceiver`), downloads and opens the chunks, saves the file and
// deletes the blob. The Rust client (`ubs_client::Session::send_file`) does the same.
import { ApiError, isNetworkError } from '@/api/client';
import { type AccountKey, FileKey } from '@/crypto';
import { decodeJson, fromBase64, toBase64 } from '@/lib/bytes';
import { inboxChunkSizes, putInboxChunk, removeInboxFile } from '@/lib/file-store';
import type { PendingFile } from '@/lib/storage';

import {
  CHUNKS_IN_FLIGHT,
  FILE_CHUNK_LEN,
  type FileApi,
  chunkCount,
  dropBlob,
  inFlight,
  isPassing,
  retryChunk,
} from './chunk-transfer';
import {
  COMMANDS_COLLECTION,
  COMMAND_SCHEMA,
  type FileCommand,
  type ReceiptStatus,
  encryptCommand,
  parseFile,
} from './commands';
/** A file that fails this often to save, for reasons other than the network, is dropped. */
export const MAX_SAVE_ATTEMPTS = 5;

export interface OutgoingFile {
  blob: Blob;
  name: string;
  type: string;
}

/** Where an upload got to, kept so that a send cut off can carry on from there. */
export interface UploadState {
  deviceId: string;
  blobId: string;
  /** The file's key, base64. */
  key: string;
  /**
   * The ID of the command that will name this file. It is made once, so that sending the command
   * again after only its answer was lost repeats the ID, which the target drops as a replay
   * instead of saving the file twice.
   */
  commandId: string;
  /** Chunks the server has, from the first. */
  sent: number;
}

export interface SendOptions {
  /** Gets the plaintext bytes uploaded so far, at the start and after each chunk. */
  onProgress?: (sentBytes: number) => Promise<void> | void;
  /** Where an earlier try got to: it carries on from there while the server keeps its blob. */
  resume?: UploadState;
  /**
   * Gets the upload's state once its blob is made and after each chunk, to pass back as `resume`.
   * With it, a send that fails for passing reasons (`isPassing`) keeps its blob for that.
   */
  saveState?: (state: UploadState) => Promise<void>;
  now?: () => number;
}

/**
 * Uploads `file` for `targetDevice` and sends that device the command naming it, resolving with
 * the command's ID, which receipts refer to. A chunk that fails on the way is tried again a few
 * times (`chunkRetry`). If the send fails for good, the blob is deleted again (best effort), so
 * it doesn't hold storage for nothing; one that may be resumed is left until it expires, an hour
 * after its latest chunk.
 */
export async function sendFile(
  api: FileApi,
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  file: OutgoingFile,
  opts: SendOptions = {},
): Promise<string> {
  const { onProgress = () => {}, saveState, now = Date.now } = opts;
  const size = file.blob.size;
  const chunks = chunkCount(size);

  // `commandId` carries over a restart: the blob may be gone because the first command arrived and was acted on.
  const begin = async (commandId: string = crypto.randomUUID()): Promise<UploadState> => {
    const blob = await api.createBlob(targetDevice, size);
    if (blob.chunks !== chunks) {
      await dropBlob(api, blob.id);
      throw new Error('The server counts this file’s chunks differently');
    }
    const fileKey = FileKey.generate();
    try {
      return {
        deviceId: targetDevice,
        blobId: blob.id,
        key: toBase64(fileKey.toBytes()),
        commandId,
        sent: 0,
      };
    } finally {
      fileKey.free();
    }
  };

  const upload = async (state: UploadState): Promise<void> => {
    await saveState?.(state);
    // Every chunk in already, only the command missing: the last goes again, which finds out
    // whether the server still has the blob.
    const from = Math.min(state.sent, chunks - 1);
    await onProgress(Math.min(size, from * FILE_CHUNK_LEN));
    const fileKey = FileKey.fromBytes(fromBase64(state.key));
    // A few at once, so they may finish out of order: `sent` counts those all in from the first.
    const done = new Set<number>();
    let sent = from;
    let uploaded = from * FILE_CHUNK_LEN;
    try {
      await inFlight(from, chunks, CHUNKS_IN_FLIGHT, async (i) => {
        const start = i * FILE_CHUNK_LEN;
        const plain = new Uint8Array(await file.blob.slice(start, start + FILE_CHUNK_LEN).arrayBuffer());
        const sealed = fileKey.sealChunk(state.blobId, i, i === chunks - 1, plain);
        await retryChunk(async () => {
          try {
            await api.putBlobChunk(state.blobId, i, sealed);
          } catch (err) {
            // Every chunk is in: an answer was lost, or this one is going again (above).
            if (!(err instanceof ApiError && err.code === 'blob_complete')) throw err;
          }
        });
        done.add(i);
        while (done.delete(sent)) sent++;
        uploaded += plain.length;
        await saveState?.({ ...state, sent });
        await onProgress(uploaded);
      });
    } finally {
      fileKey.free();
    }
  };

  const resume = opts.resume?.deviceId === targetDevice ? opts.resume : undefined;
  let state = resume ?? (await begin());
  try {
    try {
      await upload(state);
    } catch (err) {
      // Gone since: no chunk for an hour (or a day since it began), so the server deleted it. Start again.
      if (!(resume && err instanceof ApiError && err.status === 404)) throw err;
      state = await begin(state.commandId);
      await upload(state);
    }
    const command: FileCommand = {
      kind: 'file',
      id: state.commandId,
      blobId: state.blobId,
      name: file.name.slice(0, 255) || 'file',
      size,
      mime: file.type.slice(0, 100),
      key: state.key,
      senderDeviceId: sender.deviceId,
      senderName: sender.deviceName,
      sent: now(),
    };
    await api.sendCommand(targetDevice, encryptCommand(key, targetDevice, command));
    return command.id;
  } catch (err) {
    if (!(saveState && isPassing(err))) await dropBlob(api, state.blobId);
    throw err;
  }
}

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

export interface ReceiveResult {
  saved: number;
  /** Refused (receiving is off), unreadable, gone from the server, or failing too often. */
  dropped: number;
  /** Left for a later run: the network was down, or saving failed and will be tried again. */
  waiting: number;
}

/** What became of one file: `offline` stops the run, as the rest would fail the same way. */
type Outcome = 'saved' | 'dropped' | 'retry' | 'offline';

/**
 * Saves the files sent to this device, one at a time, retrying on later runs while the network
 * is down. A file that arrives while receiving is off is refused: its blob is deleted unread.
 */
/** How often a long download touches an extension API so Firefox/Chrome won't suspend the background mid-transfer. */
const DOWNLOAD_KEEPALIVE_MS = 10_000;

/** Storage quota or disk-full error from IndexedDB; retrying won't free space. */
function isQuotaError(err: unknown): boolean {
  const name = err instanceof Error ? err.name : (err as { name?: unknown } | null)?.name;
  if (name === 'QuotaExceededError' || name === 'NS_ERROR_DOM_QUOTA_REACHED') return true;
  const msg = err instanceof Error ? err.message : String(err ?? '');
  return /failed to write blobs|ioerror|no space left/i.test(msg);
}

export class FileReceiver {
  private running: Promise<ReceiveResult> | undefined;

  constructor(
    private readonly deps: {
      api: FileApi;
      key: AccountKey;
      deviceId: string;
      pending: Item<PendingFile[]>;
      /** Whether this device accepts files now. */
      enabled(): Promise<boolean>;
      /**
       * Saves the file whose decrypted chunks are in the inbox under `command.id`, resolving once
       * it is on disk (the chunks are removed after). `kept`: the chunks stay in the inbox for a
       * page to save, where the extension can't save files itself.
       */
      save(command: FileCommand, chunks: number): Promise<void | 'kept'>;
      /**
       * What became of a file, for its sender (and this device's history): `saved`, `received`
       * (kept for a page), `refused` or `failed`. Failing doesn't stop the run.
       */
      outcome(command: FileCommand, status: Exclude<ReceiptStatus, 'opened'>): Promise<void>;
      /** Lightweight extension-API ping called periodically during long downloads to prevent background suspension. */
      keepalive?(): Promise<unknown>;
    },
  ) {}

  /** Adds a file command, as it arrived, to the files waiting to be saved. */
  async add(sealed: Uint8Array, now = Date.now()): Promise<void> {
    const pending = await this.deps.pending.getValue();
    await this.deps.pending.setValue([...pending, { payload: toBase64(sealed), receivedAt: now, attempts: 0 }]);
  }

  /** Whether a file waiting to be saved reads from this blob. */
  async holds(blobId: string): Promise<boolean> {
    const pending = await this.deps.pending.getValue();
    return pending.some((entry) => this.open(entry)?.blobId === blobId);
  }

  /** Saves what it can. Concurrent calls share one run. */
  process(): Promise<ReceiveResult> {
    this.running ??= this.run().finally(() => (this.running = undefined));
    return this.running;
  }

  private async run(): Promise<ReceiveResult> {
    const result: ReceiveResult = { saved: 0, dropped: 0, waiting: 0 };
    const pending = await this.deps.pending.getValue();
    for (const [i, entry] of pending.entries()) {
      const outcome = await this.receive(entry);
      if (outcome === 'offline') {
        result.waiting += pending.length - i;
        break;
      }
      if (outcome === 'retry') result.waiting += 1;
      else result[outcome] += 1;
    }
    return result;
  }

  private async receive(entry: PendingFile): Promise<Outcome> {
    const command = this.open(entry);
    if (!command) return this.drop(entry);
    try {
      if (!(await this.deps.enabled())) {
        await removeInboxFile(command.id);
        await dropBlob(this.deps.api, command.blobId);
        await this.report(command, 'refused');
        return this.drop(entry);
      }
      const chunks = await this.download(command);
      const kept = (await this.deps.save(command, chunks)) === 'kept';
      await dropBlob(this.deps.api, command.blobId);
      if (!kept) await removeInboxFile(command.id);
      await this.remove(entry);
      await this.report(command, kept ? 'received' : 'saved');
      return 'saved';
    } catch (err) {
      return this.failed(entry, command, err);
    }
  }

  /** Downloads and opens every missing chunk into the inbox, resuming past any already stored, and checks the total size. */
  private async download(command: FileCommand): Promise<number> {
    const chunks = chunkCount(command.size);
    const existing = await inboxChunkSizes(command.id);
    const alreadyStored = [...existing.values()].reduce((sum, n) => sum + n, 0);
    const remaining = Math.max(0, command.size - alreadyStored);
    if (remaining > 0 && typeof navigator !== 'undefined' && typeof navigator.storage?.estimate === 'function') {
      const est = await navigator.storage.estimate().catch(() => undefined);
      if (est?.quota !== undefined && est?.usage !== undefined && est.quota - est.usage < remaining) {
        throw new DOMException('Not enough storage space for this file', 'QuotaExceededError');
      }
    }
    const fileKey = FileKey.fromBytes(fromBase64(command.key));
    try {
      let received = 0;
      let lastKeepalive = Date.now();
      // A few at once; each lands in the inbox under its index, so the order doesn't matter.
      await inFlight(0, chunks, CHUNKS_IN_FLIGHT, async (i) => {
        const storedSize = existing.get(i);
        if (storedSize !== undefined) {
          received += storedSize;
          return;
        }
        const sealed = await retryChunk(() => this.deps.api.getBlobChunk(command.blobId, i));
        const plain = fileKey.openChunk(command.blobId, i, i === chunks - 1, sealed);
        received += plain.length;
        await putInboxChunk(command.id, i, plain);
        const now = Date.now();
        if (this.deps.keepalive && now - lastKeepalive >= DOWNLOAD_KEEPALIVE_MS) {
          lastKeepalive = now;
          await this.deps.keepalive().catch(() => undefined);
        }
      });
      if (received !== command.size) throw new Error('The file is not the size it was sent as');
    } finally {
      fileKey.free();
    }
    return chunks;
  }

  /** What to do with a file that failed to save: wait for the network, give up on one that is gone, out of storage, or keeps failing, else try again later. */
  private async failed(entry: PendingFile, command: FileCommand, err: unknown): Promise<Outcome> {
    if (isNetworkError(err)) return 'offline';
    await removeInboxFile(command.id);
    // Gone from the server (expired, or the sender was removed): nothing to retry.
    if (err instanceof ApiError && err.status === 404) return this.drop(entry);
    console.warn('[ubs] saving a received file failed', err);
    if (isQuotaError(err) || entry.attempts + 1 >= MAX_SAVE_ATTEMPTS) {
      await dropBlob(this.deps.api, command.blobId);
      await this.report(command, 'failed');
      return this.drop(entry);
    }
    await this.update(entry, { ...entry, attempts: entry.attempts + 1 });
    return 'retry';
  }

  private async report(command: FileCommand, status: Exclude<ReceiptStatus, 'opened'>): Promise<void> {
    await this.deps
      .outcome(command, status)
      .catch((err: unknown) => console.warn('[ubs] could not report a file', err));
  }

  private open(entry: PendingFile): FileCommand | null {
    const keys = this.deps.key.collection(COMMANDS_COLLECTION);
    try {
      return parseFile(
        decodeJson(keys.decrypt(this.deps.deviceId, COMMAND_SCHEMA, fromBase64(entry.payload))),
        Date.now(),
      );
    } catch {
      return null;
    } finally {
      keys.free();
    }
  }

  private async drop(entry: PendingFile): Promise<'dropped'> {
    await this.remove(entry);
    return 'dropped';
  }

  private async remove(entry: PendingFile): Promise<void> {
    await this.update(entry, null);
  }

  private async update(entry: PendingFile, next: PendingFile | null): Promise<void> {
    const pending = await this.deps.pending.getValue();
    await this.deps.pending.setValue(pending.flatMap((p) => (p.payload !== entry.payload ? [p] : next ? [next] : [])));
  }
}
