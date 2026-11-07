// Moving a file's chunks: how many, how many at once, and trying again when the network or server fails for now.
import { ApiError, isNetworkError } from '@/api/client';

/** Plaintext bytes per chunk (`ubs_proto::FILE_CHUNK_LEN`). */
export const FILE_CHUNK_LEN = 1024 * 1024;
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
export async function inFlight(
  from: number,
  to: number,
  limit: number,
  task: (i: number) => Promise<void>,
): Promise<void> {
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
export async function retryChunk<T>(attempt: (again: boolean) => Promise<T>): Promise<T> {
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
