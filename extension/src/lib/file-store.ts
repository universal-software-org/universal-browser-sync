// IndexedDB for files on their way in or out, apart from `db.ts` so the pages can use it without
// bundling the sync code.
//
// The outbox holds files a page chose to send, until the background has sent them: a page can
// close mid-upload, and a `File` can't travel in a runtime message. The inbox holds the decrypted
// chunks of a file being received. Each chunk is stored as a Blob, which browsers keep on disk,
// so a file assembled from them with `new Blob(parts)` is never all in memory at once.
import { type DBSchema, type IDBPDatabase, openDB } from 'idb';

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
  /** Keyed by [file ID, chunk index]. */
  inbox: { key: [string, number]; value: Blob };
}

let opened: Promise<IDBPDatabase<FilesSchema>> | undefined;

function db(): Promise<IDBPDatabase<FilesSchema>> {
  opened ??= openDB<FilesSchema>(DB_NAME, 1, {
    upgrade(d) {
      d.createObjectStore('outbox', { keyPath: 'id' });
      d.createObjectStore('inbox');
    },
  });
  return opened;
}

/** Puts files in the outbox; returns their IDs, in order. */
export async function addToOutbox(files: File[]): Promise<string[]> {
  const d = await db();
  const tx = d.transaction('outbox', 'readwrite');
  const ids = files.map((file) => {
    const id = crypto.randomUUID();
    void tx.store.put({ id, file, name: file.name, type: file.type, added: Date.now() });
    return id;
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
  const tx = (await db()).transaction('outbox', 'readwrite');
  let removed = 0;
  for (let cursor = await tx.store.openCursor(); cursor; cursor = await cursor.continue()) {
    const { id, added } = cursor.value;
    if (!keep(id) && !(added >= before)) {
      await cursor.delete();
      removed += 1;
    }
  }
  await tx.done;
  return removed;
}

export async function removeFromOutbox(ids: string[]): Promise<void> {
  const tx = (await db()).transaction('outbox', 'readwrite');
  await Promise.all([...ids.map((id) => tx.store.delete(id)), tx.done]);
}

export async function putInboxChunk(fileId: string, index: number, data: Uint8Array): Promise<void> {
  await (await db()).put('inbox', new Blob([data as Uint8Array<ArrayBuffer>]), [fileId, index]);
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

/** Forgets every file in or out, as at sign-out. */
export async function clearFileStore(): Promise<void> {
  const tx = (await db()).transaction(['outbox', 'inbox'], 'readwrite');
  await Promise.all([tx.objectStore('outbox').clear(), tx.objectStore('inbox').clear(), tx.done]);
}
