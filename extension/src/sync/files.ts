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
import { inboxFile, putInboxChunk, removeInboxFile } from '@/lib/file-store';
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

/** Worth trying again: the network, the server or something in front of it failing for now. */
function isPassing(err: unknown): boolean {
  return isNetworkError(err) || (err instanceof ApiError && (err.status === 429 || err.status >= 500));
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

export interface OutgoingFile {
  blob: Blob;
  name: string;
  type: string;
}

/**
 * Uploads `file` for `targetDevice` and sends that device the command naming it, resolving with
 * the command's ID, which receipts refer to. `onProgress` gets the plaintext bytes uploaded so far
 * after each chunk. A chunk that fails on the way is tried again a few times (`chunkRetry`); if
 * anything fails for good after the blob was made, the blob is deleted again (best
 * effort), so it doesn't hold storage for nothing.
 */
export async function sendFile(
  api: FileApi,
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  file: OutgoingFile,
  onProgress: (sentBytes: number) => Promise<void> | void = () => {},
  now = Date.now,
): Promise<string> {
  const size = file.blob.size;
  const chunks = chunkCount(size);
  const blob = await api.createBlob(targetDevice, size);
  const fileKey = FileKey.generate();
  try {
    if (blob.chunks !== chunks) throw new Error('The server counts this file’s chunks differently');
    for (let i = 0; i < chunks; i++) {
      const start = i * FILE_CHUNK_LEN;
      const plain = new Uint8Array(await file.blob.slice(start, start + FILE_CHUNK_LEN).arrayBuffer());
      const sealed = fileKey.sealChunk(blob.id, i, i === chunks - 1, plain);
      await retryChunk(async (again) => {
        try {
          await api.putBlobChunk(blob.id, i, sealed);
        } catch (err) {
          // The last chunk arrived, but its answer didn't.
          if (!(again && err instanceof ApiError && err.code === 'blob_complete')) throw err;
        }
      });
      await onProgress(Math.min(size, start + FILE_CHUNK_LEN));
    }
    const command: FileCommand = {
      kind: 'file',
      id: crypto.randomUUID(),
      blobId: blob.id,
      name: file.name.slice(0, 255) || 'file',
      size,
      mime: file.type.slice(0, 100),
      key: toBase64(fileKey.toBytes()),
      senderDeviceId: sender.deviceId,
      senderName: sender.deviceName,
      sent: now(),
    };
    await api.sendCommand(targetDevice, encryptCommand(key, targetDevice, command));
    return command.id;
  } catch (err) {
    await api.deleteBlob(blob.id).catch(() => {});
    throw err;
  } finally {
    fileKey.free();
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
        await this.deps.api.deleteBlob(command.blobId).catch(() => {});
        await this.report(command, 'refused');
        return this.drop(entry);
      }
      const chunks = chunkCount(command.size);
      const fileKey = FileKey.fromBytes(fromBase64(command.key));
      try {
        let received = 0;
        for (let i = 0; i < chunks; i++) {
          const sealed = await retryChunk(() => this.deps.api.getBlobChunk(command.blobId, i));
          const plain = fileKey.openChunk(command.blobId, i, i === chunks - 1, sealed);
          received += plain.length;
          await putInboxChunk(command.id, i, plain);
        }
        if (received !== command.size) throw new Error('The file is not the size it was sent as');
      } finally {
        fileKey.free();
      }
      const kept = (await this.deps.save(command, chunks)) === 'kept';
      await this.deps.api.deleteBlob(command.blobId).catch(() => {});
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
        await this.deps.api.deleteBlob(command.blobId).catch(() => {});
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
