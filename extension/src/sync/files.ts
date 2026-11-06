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
import { putInboxChunk, removeInboxFile } from '@/lib/file-store';
import type { PendingFile } from '@/lib/storage';

import {
  COMMANDS_COLLECTION,
  COMMAND_SCHEMA,
  type FileCommand,
  type ReceiptStatus,
  encryptCommand,
  parseFile,
} from './commands';

/** Plaintext bytes per chunk (`ubs_proto::FILE_CHUNK_LEN`). */
export const FILE_CHUNK_LEN = 1024 * 1024;
/** A file that fails this often to save, for reasons other than the network, is dropped. */
export const MAX_SAVE_ATTEMPTS = 5;

/**
 * Waits before each further try of a chunk that failed on the way: the network, a server error or
 * the server asking it to slow down. With these, a chunk gets 15 s to get through before its file
 * fails. Tests shorten them.
 */
export const chunkRetry = { delaysMs: [1000, 2000, 4000, 8000] };

/**
 * Chunks uploaded or downloaded at once. One at a time, each costs a round trip, which over a
 * distant server leaves much of the link idle.
 */
export const CHUNKS_IN_FLIGHT = 4;

/**
 * Runs `task` for each index from `from` up to `to`, `limit` at a time, in order of starting. The
 * first failure stops further starts, and is thrown once those under way have settled.
 */
async function inFlight(from: number, to: number, limit: number, task: (i: number) => Promise<void>): Promise<void> {
  let next = from;
  let failure: { err: unknown } | undefined;
  const worker = async () => {
    while (!failure && next < to) {
      const i = next++;
      try {
        await task(i);
      } catch (err) {
        failure ??= { err };
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, to - from) }, worker));
  if (failure) throw failure.err;
}

/**
 * Worth trying again: the network, the server or something in front of it failing for now. A server
 * whose disk is full (`server_full`) isn't: that lasts until someone frees space.
 */
export function isPassing(err: unknown): boolean {
  if (err instanceof ApiError) return err.code !== 'server_full' && (err.status === 429 || err.status >= 500);
  return isNetworkError(err);
}

/** Runs `attempt` (one chunk's request), trying again while it fails for passing reasons. */
async function retryChunk<T>(attempt: (again: boolean) => Promise<T>): Promise<T> {
  for (let i = 0; ; i++) {
    try {
      return await attempt(i > 0);
    } catch (err) {
      const delay = chunkRetry.delaysMs[i];
      if (delay === undefined || !isPassing(err)) throw err;
      await new Promise((resolve) => setTimeout(resolve, delay));
    }
  }
}

/** How many chunks a file of `size` bytes is sealed in. An empty file is one empty chunk. */
export function chunkCount(size: number): number {
  return Math.max(1, Math.ceil(size / FILE_CHUNK_LEN));
}

export interface FileApi {
  createBlob(targetDevice: string, size: number): Promise<{ id: string; chunks: number }>;
  putBlobChunk(id: string, index: number, sealed: Uint8Array): Promise<boolean>;
  getBlobChunk(id: string, index: number): Promise<Uint8Array>;
  deleteBlob(id: string): Promise<void>;
  sendCommand(targetDevice: string, payload: Uint8Array): Promise<string>;
}

/** Best effort: a blob that could not be deleted expires on the server anyway. */
export function dropBlob(api: Pick<FileApi, 'deleteBlob'>, id: string): Promise<void> {
  return api.deleteBlob(id).catch(() => {});
}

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

  const begin = async (): Promise<UploadState> => {
    const blob = await api.createBlob(targetDevice, size);
    if (blob.chunks !== chunks) {
      await dropBlob(api, blob.id);
      throw new Error('The server counts this file’s chunks differently');
    }
    const fileKey = FileKey.generate();
    try {
      return { deviceId: targetDevice, blobId: blob.id, key: toBase64(fileKey.toBytes()), sent: 0 };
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
      state = await begin();
      await upload(state);
    }
    const command: FileCommand = {
      kind: 'file',
      id: crypto.randomUUID(),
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

/** Characters Windows, macOS or the browsers' download APIs refuse in a file name. */
const UNSAFE_CHARS = /[\u0000-\u001f\u007f<>:"/\\|?*~]/g;
const RESERVED = /^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i;
const MAX_NAME = 120;

/**
 * A name another device chose, made safe to save under: no directories, no characters a file system or
 * the downloads API refuses, no leading dots (hidden files) or trailing dots and spaces (which
 * Windows drops), no reserved device names, and not too long, keeping the extension.
 */
export function sanitizeFilename(name: string): string {
  // A name with a path keeps its last part.
  let clean = (name.split(/[/\\]/).pop() ?? '')
    .replace(UNSAFE_CHARS, '_')
    .replace(/^[.\s]+/, '')
    .replace(/[.\s]+$/, '');
  if (RESERVED.test(clean)) clean = `_${clean}`;
  if (clean.length > MAX_NAME) {
    const dot = clean.lastIndexOf('.');
    const ext = dot > 0 && clean.length - dot <= 16 ? clean.slice(dot) : '';
    clean = clean.slice(0, MAX_NAME - ext.length) + ext;
  }
  return clean || 'file';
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
    },
  ) {}

  /** Adds a file command, as it arrived, to the files waiting to be saved. */
  async add(sealed: Uint8Array, now = Date.now()): Promise<void> {
    const pending = await this.deps.pending.getValue();
    await this.deps.pending.setValue([...pending, { payload: toBase64(sealed), receivedAt: now, attempts: 0 }]);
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
        await dropBlob(this.deps.api, command.blobId);
        await this.report(command, 'refused');
        return this.drop(entry);
      }
      const chunks = chunkCount(command.size);
      const fileKey = FileKey.fromBytes(fromBase64(command.key));
      try {
        let received = 0;
        // A few at once; each lands in the inbox under its index, so the order doesn't matter.
        await inFlight(0, chunks, CHUNKS_IN_FLIGHT, async (i) => {
          const sealed = await retryChunk(() => this.deps.api.getBlobChunk(command.blobId, i));
          const plain = fileKey.openChunk(command.blobId, i, i === chunks - 1, sealed);
          received += plain.length;
          await putInboxChunk(command.id, i, plain);
        });
        if (received !== command.size) throw new Error('The file is not the size it was sent as');
      } finally {
        fileKey.free();
      }
      const kept = (await this.deps.save(command, chunks)) === 'kept';
      await dropBlob(this.deps.api, command.blobId);
      if (!kept) await removeInboxFile(command.id);
      await this.remove(entry);
      await this.report(command, kept ? 'received' : 'saved');
      return 'saved';
    } catch (err) {
      if (isNetworkError(err)) return 'offline';
      await removeInboxFile(command.id);
      // Gone from the server (expired, or the sender was removed): nothing to retry.
      if (err instanceof ApiError && err.status === 404) return this.drop(entry);
      console.warn('[ubs] saving a received file failed', err);
      if (entry.attempts + 1 >= MAX_SAVE_ATTEMPTS) {
        await dropBlob(this.deps.api, command.blobId);
        await this.report(command, 'failed');
        return this.drop(entry);
      }
      await this.update(entry, { ...entry, attempts: entry.attempts + 1 });
      return 'retry';
    }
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
