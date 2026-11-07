// What this device sent and received: tabs and files, with where each has got to. Receipts from
// the other device (see `commands.ts`) move a sent entry on, so the sender sees a tab opened or a
// file saved. Only the background writes it; edits run one at a time, so none is lost.
//
// The list lives in memory until the browser closes. Received files waiting to be saved are the
// exception: their entries are also kept in `waiting`, on disk like the files, and `restore` puts
// them back after a restart.
import { Serial } from '@/lib/serial';
import type { ShareEntry, ShareStatus } from '@/lib/page-state';

import type { ReceiptStatus } from './commands';

/** Entries kept at most, and for at most this long; see `prune` for what is kept regardless. */
export const HISTORY_MAX_ITEMS = 100;
export const HISTORY_MAX_AGE_MS = 30 * 24 * 3600 * 1000;

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

/** Still moving, or a file still waiting in the inbox to be saved: never forgotten. */
export function isActive(e: ShareEntry): boolean {
  return e.status === 'waiting' || e.status === 'sending' || e.status === 'queued' || e.chunks !== undefined;
}

/** How far along a status is, so a late or repeated receipt never moves an entry back. */
const RANK: Record<ShareStatus, number> = {
  queued: 0,
  waiting: 0,
  sending: 1,
  failed: 1,
  // A receipt still moves it on: the other device got it first.
  cancelled: 1,
  sent: 2,
  received: 3,
  opened: 4,
  saved: 4,
  refused: 4,
  unsaved: 4,
};

/** Whether `status` is no earlier than `than` in an entry's progress; a late or repeated receipt never moves an entry back. */
function isAtLeast(status: ShareStatus, than: ShareStatus): boolean {
  return RANK[status] >= RANK[than];
}

const FROM_RECEIPT: Record<ReceiptStatus, ShareStatus> = {
  opened: 'opened',
  received: 'received',
  saved: 'saved',
  refused: 'refused',
  failed: 'unsaved',
};

export class ShareHistory {
  private readonly edits = new Serial();

  constructor(
    private readonly store: Item<ShareEntry[]>,
    private readonly waiting: Item<ShareEntry[]>,
    private readonly now: () => number = Date.now,
  ) {}

  /**
   * Brings back files still waiting to be saved that the list lost, as when the browser restarted,
   * and queues again the files whose sending the last background stopped in the middle of, to
   * carry on after the next sync. Call it first, as the background starts: it reads `waiting` in turn
   * with the edits, before any of them rewrites it, and no file is being sent yet.
   */
  restore(): Promise<void> {
    return this.edit(async (list) => {
      const waiting = (await this.waiting.getValue()).filter((w) => !list.some((e) => e.id === w.id));
      return [...list, ...waiting]
        .map((e) =>
          e.direction === 'sent' && e.kind === 'file' && (e.status === 'waiting' || e.status === 'sending')
            ? { ...e, status: 'queued' as const, error: 'Stopped before it finished', changed: this.now() }
            : e,
        )
        .sort((a, b) => b.at - a.at);
    });
  }

  list(): Promise<ShareEntry[]> {
    return this.store.getValue();
  }

  async find(id: string): Promise<ShareEntry | undefined> {
    return (await this.list()).find((e) => e.id === id);
  }

  /** Adds `entry` as the newest, replacing any with the same ID. */
  add(entry: Omit<ShareEntry, 'changed'>): Promise<void> {
    return this.edit((list) => [{ ...entry, changed: this.now() }, ...list.filter((e) => e.id !== entry.id)]);
  }

  update(id: string, patch: Partial<ShareEntry>): Promise<void> {
    const changed = patch.status ? { changed: this.now() } : {};
    return this.edit((list) => list.map((e) => (e.id === id ? { ...e, ...patch, ...changed } : e)));
  }

  /**
   * Moves the sent entry for command `ref`, to `from`, on to the receipt's status. A receipt
   * from another device than the one it was sent to, or one that would move it back, is ignored.
   */
  applyReceipt(ref: string, from: string, status: ReceiptStatus): Promise<void> {
    const next = FROM_RECEIPT[status];
    return this.edit((list) =>
      list.map((e) =>
        e.direction === 'sent' && e.commandId === ref && e.deviceId === from && isAtLeast(next, e.status)
          ? { ...e, status: next, changed: this.now(), error: undefined }
          : e,
      ),
    );
  }

  /** Removes entries; resolves with what was removed. */
  async remove(keep: (e: ShareEntry) => boolean): Promise<ShareEntry[]> {
    let removed: ShareEntry[] = [];
    await this.edit((list) => {
      removed = list.filter((e) => !keep(e));
      return list.filter(keep);
    });
    return removed;
  }

  private edit(change: (list: ShareEntry[]) => ShareEntry[] | Promise<ShareEntry[]>): Promise<void> {
    return this.edits.run(async () => {
      const list = this.prune(await change(await this.store.getValue()));
      await this.store.setValue(list);
      await this.waiting.setValue(list.filter((e) => e.chunks !== undefined));
    });
  }

  /** Newest first, the newest `HISTORY_MAX_ITEMS` within `HISTORY_MAX_AGE_MS`, plus any still active. */
  private prune(list: ShareEntry[]): ShareEntry[] {
    const oldest = this.now() - HISTORY_MAX_AGE_MS;
    return list.filter((e, i) => isActive(e) || (i < HISTORY_MAX_ITEMS && e.at >= oldest));
  }
}
