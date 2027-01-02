// IndexedDB for files on their way in or out, apart from `db.ts` so the pages can use it without
// bundling the sync code.
//
// The outbox holds files a page chose to send, until the background has sent them: a page can
// close mid-upload, and a `File` can't travel in a runtime message. Beside each file being sent,
// `uploads` keeps where its upload got to, file key included, so a send cut off can carry on. The inbox holds the decrypted
// chunks of a file being received. Each chunk is stored as a Blob, which browsers keep on disk,
// so a file assembled from them with `new Blob(parts)` is never all in memory at once.
import { type DBSchema, type IDBPDatabase, openDB } from 'idb';

import type { UploadState } from '@/sync/files';

const DB_NAME = 'ubs-files';

export interface OutboxEntry {
  id: string;
  file: Blob;
  name: string;
  type: string;
  /** When a page put it there (ms). */
  added: number;
}

interface FilesSchema extends DBSchema {
  outbox: { key: string; value: OutboxEntry };
  /** Keyed by outbox ID. */
  uploads: { key: string; value: UploadState };
  /** Keyed by [file ID, chunk index]. */
  inbox: { key: [string, number]; value: Blob };
}

let opened: Promise<IDBPDatabase<FilesSchema>> | undefined;

function db(): Promise<IDBPDatabase<FilesSchema>> {
  opened ??= openDB<FilesSchema>(DB_NAME, 2, {
    upgrade(d, from) {
      if (from < 1) {
        d.createObjectStore('outbox', { keyPath: 'id' });
        d.createObjectStore('inbox');
      }
      if (from < 2) d.createObjectStore('uploads');
    },
  });
  return opened;
}

/** Puts files in the outbox, all or none, under `ids` if given; returns their IDs, in order. */
export async function addToOutbox(files: File[], ids = files.map(() => crypto.randomUUID())): Promise<string[]> {
  const d = await db();
  const tx = d.transaction('outbox', 'readwrite');
  files.forEach((file, i) => {
    void tx.store.put({ id: ids[i]!, file, name: file.name, type: file.type, added: Date.now() });
  });
  await tx.done;
  return ids;
}

export async function outboxEntry(id: string): Promise<OutboxEntry | undefined> {
  return (await db()).get('outbox', id);
}

/**
 * Removes outbox files put there before `before` that `keep` doesn't want, as when the browser
 * closed with them unsent and their history went; resolves with how many.
 */
export async function pruneOutbox(before: number, keep: (id: string) => boolean): Promise<number> {
  const tx = (await db()).transaction(['outbox', 'uploads'], 'readwrite');
  const uploads = tx.objectStore('uploads');
  let removed = 0;
  for (let cursor = await tx.objectStore('outbox').openCursor(); cursor; cursor = await cursor.continue()) {
    const { id, added } = cursor.value;
    if (!keep(id) && !(added >= before)) {
      await cursor.delete();
      await uploads.delete(id);
      removed += 1;
    }
  }
  await tx.done;
  return removed;
}

/** Removes files from the outbox, with where their uploads got to. */
export async function removeFromOutbox(ids: string[]): Promise<void> {
  const tx = (await db()).transaction(['outbox', 'uploads'], 'readwrite');
  await Promise.all([
    ...ids.flatMap((id) => [tx.objectStore('outbox').delete(id), tx.objectStore('uploads').delete(id)]),
    tx.done,
  ]);
}

/** Where the upload of outbox file `id` got to, if it started. */
export async function uploadState(id: string): Promise<UploadState | undefined> {
  return (await db()).get('uploads', id);
}

export async function saveUploadState(id: string, state: UploadState): Promise<void> {
  await (await db()).put('uploads', state, id);
}

export async function putInboxChunk(fileId: string, index: number, data: Uint8Array): Promise<void> {
  await (await db()).put('inbox', new Blob([data as Uint8Array<ArrayBuffer>]), [fileId, index]);
}

/** Sizes of chunks already stored in the inbox for `fileId`, so an interrupted download can resume. */
export async function inboxChunkSizes(fileId: string): Promise<Map<number, number>> {
  const sizes = new Map<number, number>();
  const tx = (await db()).transaction('inbox');
  const range = IDBKeyRange.bound([fileId, 0], [fileId, Infinity]);
  for (let cursor = await tx.store.openCursor(range); cursor; cursor = await cursor.continue()) {
    sizes.set(cursor.key[1], cursor.value.size);
  }
  await tx.done;
  return sizes;
}

/** The received file, from its stored chunks, or null if any is missing. */
export async function inboxFile(fileId: string, chunks: number, type: string): Promise<Blob | null> {
  const tx = (await db()).transaction('inbox');
  const parts = await Promise.all(Array.from({ length: chunks }, (_, i) => tx.store.get([fileId, i])));
  await tx.done;
  if (parts.some((p) => p === undefined)) return null;
  return new Blob(parts as Blob[], { type });
}

export async function removeInboxFile(fileId: string): Promise<void> {
  const range = IDBKeyRange.bound([fileId, 0], [fileId, Infinity]);
  await (await db()).delete('inbox', range);
}

/** Removes inbox chunks for files no longer referenced by `keep`; returns how many chunks were deleted. */
export async function pruneInbox(keep: (fileId: string) => boolean): Promise<number> {
  const tx = (await db()).transaction('inbox', 'readwrite');
  let removed = 0;
  for (let cursor = await tx.store.openCursor(); cursor; cursor = await cursor.continue()) {
    if (!keep(cursor.key[0])) {
      await cursor.delete();
      removed += 1;
    }
  }
  await tx.done;
  return removed;
}

/** Forgets every file in or out, as at sign-out. */
export async function clearFileStore(): Promise<void> {
  const tx = (await db()).transaction(['outbox', 'uploads', 'inbox'], 'readwrite');
  await Promise.all([
    tx.objectStore('outbox').clear(),
    tx.objectStore('uploads').clear(),
    tx.objectStore('inbox').clear(),
    tx.done,
  ]);
}

/** Storage quota or disk-full error from IndexedDB; retrying won't free space. */
export function isQuotaError(err: unknown): boolean {
  const name = err instanceof Error ? err.name : (err as { name?: unknown } | null)?.name;
  if (name === 'QuotaExceededError' || name === 'NS_ERROR_DOM_QUOTA_REACHED') return true;
  const msg = err instanceof Error ? err.message : typeof err === 'string' ? err : '';
  return /failed to write blobs|ioerror|no space left/i.test(msg);
}
