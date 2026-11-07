import { describe, expect, it } from 'vitest';

import type { ShareEntry } from '../src/lib/page-state';
import { canCancel, canDiscard, canRetry } from '../src/lib/share-status';

const entry = (over: Partial<ShareEntry>): ShareEntry => ({
  id: 'f1',
  direction: 'sent',
  kind: 'file',
  title: 'a.txt',
  deviceId: 'd',
  deviceName: 'Phone',
  at: 0,
  status: 'sending',
  changed: 0,
  ...over,
});

describe('share history actions', () => {
  it('retries only a failed sent file that is still kept', () => {
    expect(canRetry(entry({ status: 'failed' }))).toBe(true);
    expect(canRetry(entry({ status: 'failed', noFile: true }))).toBe(false);
    expect(canRetry(entry({ status: 'sent' }))).toBe(false);
    expect(canRetry(entry({ status: 'failed', kind: 'tab' }))).toBe(false);
  });

  it('cancels a sent file the other device has not got yet', () => {
    for (const status of ['queued', 'waiting', 'sending', 'failed', 'sent'] as const) {
      expect(canCancel(entry({ status }))).toBe(true);
    }
    expect(canCancel(entry({ status: 'cancelled' }))).toBe(false);
    expect(canCancel(entry({ noFile: true }))).toBe(false);
    expect(canCancel(entry({ direction: 'received', status: 'received', chunks: 2 }))).toBe(false);
  });

  it('discards a received file waiting in the inbox', () => {
    expect(canDiscard(entry({ direction: 'received', status: 'received', chunks: 2 }))).toBe(true);
    expect(canDiscard(entry({ direction: 'received', status: 'saved', chunks: 2 }))).toBe(false);
    expect(canDiscard(entry({ direction: 'received', status: 'received' }))).toBe(false);
  });
});
