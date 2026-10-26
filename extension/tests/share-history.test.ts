import { describe, expect, it } from 'vitest';

import type { ShareEntry } from '@/lib/page-state';
import { HISTORY_MAX_AGE_MS, HISTORY_MAX_ITEMS, ShareHistory } from '@/sync/share-history';

import { memoryItem } from './helpers';

const sentTab = (id: string, at: number): Omit<ShareEntry, 'changed'> => ({
  id,
  commandId: id,
  direction: 'sent',
  kind: 'tab',
  title: id,
  url: `https://example.com/${id}`,
  deviceId: 'phone',
  deviceName: 'Phone',
  at,
  status: 'sent',
});

function history(now = { t: 1_000_000_000 }) {
  const store = memoryItem<ShareEntry[]>([]);
  const waiting = memoryItem<ShareEntry[]>([]);
  return { store, waiting, now, h: new ShareHistory(store, waiting, () => now.t) };
}

describe('ShareHistory', () => {
  it('keeps the newest first, replacing an entry with the same ID', async () => {
    const { h } = history();
    await h.add(sentTab('a', 1));
    await h.add(sentTab('b', 2));
    await h.add({ ...sentTab('a', 3), title: 'again' });
    expect((await h.list()).map((e) => [e.id, e.title])).toEqual([
      ['a', 'again'],
      ['b', 'b'],
    ]);
  });

  it('moves a sent entry on with receipts from its device, never back', async () => {
    const { h, now } = history();
    await h.add({ ...sentTab('f', now.t), kind: 'file' });
    now.t += 1000;
    await h.applyReceipt('f', 'phone', 'received');
    expect(await h.find('f')).toMatchObject({ status: 'received', changed: now.t });
    await h.applyReceipt('f', 'phone', 'saved');
    expect((await h.find('f'))?.status).toBe('saved');
    // A late or repeated receipt doesn't undo it.
    await h.applyReceipt('f', 'phone', 'received');
    expect((await h.find('f'))?.status).toBe('saved');
  });

  it('ignores receipts from another device, or for something it didn’t send', async () => {
    const { h } = history();
    await h.add(sentTab('t', 1));
    await h.add({ ...sentTab('r', 2), direction: 'received', status: 'opened' });
    await h.applyReceipt('t', 'laptop', 'opened');
    await h.applyReceipt('r', 'phone', 'opened');
    expect((await h.find('t'))?.status).toBe('sent');
    expect((await h.find('r'))?.direction).toBe('received');
  });

  it('turns a failed receipt into unsaved', async () => {
    const { h } = history();
    await h.add(sentTab('f', 1));
    await h.applyReceipt('f', 'phone', 'failed');
    expect((await h.find('f'))?.status).toBe('unsaved');
  });

  it('forgets old and excess entries, but not active ones or files waiting to be saved', async () => {
    const { h, now } = history();
    await h.add({ ...sentTab('uploading', now.t - HISTORY_MAX_AGE_MS - 1), status: 'sending' });
    await h.add({
      ...sentTab('unsaved', now.t - HISTORY_MAX_AGE_MS - 1),
      direction: 'received',
      kind: 'file',
      status: 'received',
      chunks: 1,
    });
    await h.add(sentTab('old', now.t - HISTORY_MAX_AGE_MS - 1));
    for (let i = 0; i < HISTORY_MAX_ITEMS; i++) await h.add(sentTab(`n${i}`, now.t));
    const ids = (await h.list()).map((e) => e.id);
    expect(ids).toHaveLength(HISTORY_MAX_ITEMS + 2);
    expect(ids).toContain('uploading');
    expect(ids).toContain('unsaved');
    expect(ids).not.toContain('old');
  });

  it('keeps files waiting to be saved apart, and brings them back after a restart', async () => {
    const { h, waiting } = history();
    await h.add(sentTab('t', 1));
    await h.add({ ...sentTab('f', 2), direction: 'received', kind: 'file', status: 'received', chunks: 1 });
    expect((await waiting.getValue()).map((e) => e.id)).toEqual(['f']);

    // The browser restarted: the in-memory list is empty, the waiting file is still on disk.
    const restarted = new ShareHistory(memoryItem<ShareEntry[]>([]), waiting);
    // An edit right after start-up doesn't wipe the waiting file before it is restored.
    const restoring = restarted.restore();
    await restarted.add(sentTab('new', Date.now()));
    await restoring;
    expect((await restarted.list()).map((e) => e.id)).toEqual(['new', 'f']);
    await restarted.remove((e) => e.id !== 'new');
    expect((await restarted.list()).map((e) => e.id)).toEqual(['f']);
    await restarted.restore();
    expect(await restarted.list()).toHaveLength(1);

    // Once saved and cleaned up, it isn't kept any more.
    await restarted.update('f', { chunks: undefined });
    expect(await waiting.getValue()).toEqual([]);
  });

  it('marks failed the files the last background was still sending, so they can be retried', async () => {
    const { store, waiting, now, h } = history();
    const file = { ...sentTab('x', 1), kind: 'file' as const, size: 10 };
    await h.add({ ...file, id: 'sending', status: 'sending', sentBytes: 5 });
    await h.add({ ...file, id: 'waiting', status: 'waiting' });
    await h.add({ ...file, id: 'sent', status: 'sent' });
    await h.add({ ...sentTab('tab', 1), status: 'queued' });
    now.t += 1000;

    const restarted = new ShareHistory(store, waiting, () => now.t);
    await restarted.restore();
    const status = Object.fromEntries((await restarted.list()).map((e) => [e.id, [e.status, e.error]]));
    expect(status).toEqual({
      sending: ['failed', 'stopped before it finished'],
      waiting: ['failed', 'stopped before it finished'],
      sent: ['sent', undefined],
      tab: ['queued', undefined],
    });
    expect((await restarted.find('sending'))!.changed).toBe(now.t);
  });

  it('removes what doesn’t pass, returning it', async () => {
    const { h } = history();
    await h.add(sentTab('a', 1));
    await h.add({ ...sentTab('b', 2), status: 'waiting' });
    const removed = await h.remove((e) => e.status === 'waiting');
    expect(removed.map((e) => e.id)).toEqual(['a']);
    expect((await h.list()).map((e) => e.id)).toEqual(['b']);
  });

  it('keeps editing after an edit fails', async () => {
    const { h, store } = history();
    const setValue = store.setValue;
    store.setValue = () => Promise.reject(new Error('quota'));
    await expect(h.add(sentTab('a', 1))).rejects.toThrow('quota');
    store.setValue = setValue;
    await h.add(sentTab('b', 2));
    expect((await h.list()).map((e) => e.id)).toEqual(['b']);
  });
});
