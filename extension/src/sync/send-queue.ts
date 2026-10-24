// Send-tab commands that could not reach the server yet.
//
// A tab is sealed when it is sent (that is where the key is needed) and the sealed bytes are
// queued, so nothing readable sits in storage and a retry sends exactly what the first try
// would have. If the first try did arrive and only its answer was lost, the retry repeats the
// same command ID, which the receiving device drops as a replay.
import { ApiError, isMoved, isMoving, isNetworkError } from '@/api/client';
import type { AccountKey } from '@/crypto';
import { fromBase64, toBase64 } from '@/lib/bytes';
import type { QueuedCommand } from '@/lib/storage';

import { type CommandApi, buildTabCommand } from './commands';

/** Older than this and a tab is probably not wanted any more. */
export const QUEUE_MAX_AGE_MS = 24 * 3600 * 1000;
export const QUEUE_MAX_ITEMS = 50;

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

export interface FlushResult {
  sent: number;
  /** Refused by the server (device removed, its queue full) or too old; will not be retried. */
  dropped: number;
  remaining: number;
}

export class SendQueue {
  private flushing: Promise<FlushResult> | undefined;

  constructor(
    private readonly store: Item<QueuedCommand[]>,
    private readonly now: () => number = Date.now,
  ) {}

  async size(): Promise<number> {
    return (await this.store.getValue()).length;
  }

  async add(targetDevice: string, payload: Uint8Array): Promise<void> {
    const queue = await this.store.getValue();
    if (queue.length >= QUEUE_MAX_ITEMS) throw new Error('Too many tabs are waiting to send. Try again when online.');
    await this.store.setValue([
      ...queue,
      { id: crypto.randomUUID(), targetDevice, payload: toBase64(payload), queuedAt: this.now() },
    ]);
  }

  /** Sends what it can, oldest first, stopping at the first sign the network is still down. */
  flush(api: Pick<CommandApi, 'sendCommand'>): Promise<FlushResult> {
    // Two flushes at once would send each item twice; share the running one.
    this.flushing ??= this.run(api).finally(() => (this.flushing = undefined));
    return this.flushing;
  }

  private async run(api: Pick<CommandApi, 'sendCommand'>): Promise<FlushResult> {
    const result: FlushResult = { sent: 0, dropped: 0, remaining: 0 };
    for (const item of await this.store.getValue()) {
      if (this.now() - item.queuedAt > QUEUE_MAX_AGE_MS) {
        await this.remove(item.id);
        result.dropped += 1;
        continue;
      }
      try {
        await api.sendCommand(item.targetDevice, fromBase64(item.payload));
        result.sent += 1;
      } catch (err) {
        // Still offline, signed out (the sign-out path clears the queue), or the account is
        // moving to another cell: try again later.
        if (isNetworkError(err) || (err instanceof ApiError && err.status === 401) || isMoved(err) || isMoving(err))
          break;
        // The server said no (device removed, its queue is full): retrying cannot help.
        if (!(err instanceof ApiError)) throw err;
        result.dropped += 1;
      }
      await this.remove(item.id);
    }
    result.remaining = await this.size();
    return result;
  }

  private async remove(id: string): Promise<void> {
    await this.store.setValue((await this.store.getValue()).filter((q) => q.id !== id));
  }
}

/** Sends a tab now, or queues it if the server cannot be reached. */
export async function sendOrQueue(
  api: Pick<CommandApi, 'sendCommand'>,
  queue: SendQueue,
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  tab: { url: string; title: string },
): Promise<'sent' | 'queued'> {
  const payload = buildTabCommand(key, sender, targetDevice, tab);
  try {
    await api.sendCommand(targetDevice, payload);
    return 'sent';
  } catch (err) {
    if (!isNetworkError(err)) throw err;
    await queue.add(targetDevice, payload);
    return 'queued';
  }
}
