// Uploads of several collections as one request: a page visit changes both the tabs and the history.
import { ApiError, type CollectionUpload, type RecordUpload, type UploadResult } from '@/api/client';
import type { RecordApi } from '@/sync/engine';

export interface TogetherApi extends RecordApi {
  /** All of them or, if the server refuses any, none. */
  uploadCollections(uploads: CollectionUpload[]): Promise<UploadResult[]>;
}

/** How long an upload waits for the others. One may itself wait for a sync that waits for this one. */
const MAX_WAIT_MS = 100;
/** Larger uploads gain nothing from company. */
const MAX_BYTES = 64 * 1024;
/** Refusals that may be about one of the collections only. */
const REFUSED = [400, 403, 409, 412, 413, 507];

interface Waiting {
  upload: CollectionUpload;
  resolve(result: UploadResult): void;
  reject(err: unknown): void;
}

/**
 * The API for `syncs` syncs of different collections that run at the same time: their uploads wait
 * for each other and go together. To each sync it looks as if its upload went alone.
 */
export class Together implements RecordApi {
  private waiting: Waiting[] = [];
  private timer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    private readonly api: TogetherApi,
    private syncs: number,
  ) {}

  getRecords(...args: Parameters<RecordApi['getRecords']>): ReturnType<RecordApi['getRecords']> {
    return this.api.getRecords(...args);
  }

  uploadRecords(collection: string, records: RecordUpload[], since?: number): Promise<UploadResult> {
    if (bytesOf(records) > MAX_BYTES) return this.api.uploadRecords(collection, records, since);
    return new Promise((resolve, reject) => {
      this.waiting.push({ upload: { collection, records, since }, resolve, reject });
      this.timer ??= setTimeout(() => this.send(), MAX_WAIT_MS);
      this.sendIfComplete();
    });
  }

  /** One of the syncs is over: no upload of it will come. */
  finished(): void {
    this.syncs -= 1;
    this.sendIfComplete();
  }

  private sendIfComplete(): void {
    if (this.waiting.length > 0 && this.waiting.length >= this.syncs) this.send();
  }

  private send(): void {
    clearTimeout(this.timer);
    this.timer = undefined;
    const waiting = this.waiting;
    this.waiting = [];
    void this.upload(waiting);
  }

  private async upload(waiting: Waiting[]): Promise<void> {
    if (waiting.length > 1) {
      try {
        const results = await this.api.uploadCollections(waiting.map((w) => w.upload));
        waiting.forEach((w, i) => w.resolve(results[i]!));
        return;
      } catch (err) {
        if (!(err instanceof ApiError && REFUSED.includes(err.status))) {
          for (const w of waiting) w.reject(err);
          return;
        }
      }
    }
    // Alone, or nothing was written: each finds out for itself.
    for (const w of waiting) {
      await this.api.uploadRecords(w.upload.collection, w.upload.records, w.upload.since).then(
        (r) => w.resolve(r),
        (err) => w.reject(err),
      );
    }
  }
}

function bytesOf(records: RecordUpload[]): number {
  return records.reduce((sum, r) => sum + r.payload.length, 0);
}
