// The background's side of sending files: the outbox, the history, and carrying on a cut-off send.
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

import { Controller } from '@/background/controller';
import { addToOutbox, uploadState } from '@/lib/file-store';
import { devicesItem, shareHistoryItem } from '@/lib/page-state';
import { FILE_CHUNK_LEN, chunkRetry } from '@/sync/chunk-transfer';

import { ApiError } from '@/api/client';

import { PASSPHRASE, addDevice, serverUrl, setLimits, uniqueLogin } from './helpers';

beforeAll(() => {
  chunkRetry.delaysMs = [0, 0, 0, 0];
});

afterEach(() => {
  vi.restoreAllMocks();
});

/** The chunk indices `fetch` was asked to upload, failing those `fail` says to as offline. */
function watchUploads(fail: (index: number) => boolean | Promise<boolean>) {
  const put: number[] = [];
  const real = globalThis.fetch;
  vi.spyOn(globalThis, 'fetch').mockImplementation((input, init) => {
    const url = input instanceof Request ? input.url : String(input);
    const chunk = /\/chunks\/(\d+)$/.exec(url);
    if (chunk && (init?.method ?? (input instanceof Request ? input.method : 'GET')) === 'PUT') {
      const index = Number(chunk[1]);
      put.push(index);
      return Promise.resolve(fail(index)).then((offline) =>
        offline ? Promise.reject(new TypeError('Failed to fetch')) : real(input, init),
      );
    }
    return real(input, init);
  });
  return put;
}

/** A signed-in controller with another device that takes files, and a file of `size` in its outbox. */
async function sending(size: number) {
  const login = uniqueLogin();
  const controller = new Controller('firefox');
  await controller.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Laptop' });
  await setLimits(login, { max_file_bytes: 16 * FILE_CHUNK_LEN });
  const other = await addDevice({ login });
  await devicesItem.setValue([
    { id: other.deviceId, name: 'Phone', browser: 'firefox', receivesFiles: true, last_seen: 0, current: false },
  ]);
  const [id] = await addToOutbox([new File([new Uint8Array(size).fill(7)], 'file.bin')]);
  const handlers = controller.handlers();
  const files = (controller as unknown as { files: { uploads: Promise<void> } }).files;
  return {
    controller,
    other,
    id: id!,
    handlers,
    used: async () => (await other.client.usage()).used_bytes,
    entry: async () => (await shareHistoryItem.getValue()).find((e) => e.id === id)!,
    send: async () => {
      await handlers.sendFiles({ type: 'sendFiles', deviceId: other.deviceId, fileIds: [id!] });
      await files.uploads;
    },
    settle: () => files.uploads,
  };
}

describe('handing files over from a page', () => {
  it('sends what reached the outbox when the page lets go, and fails what didn’t', async () => {
    const t = await sending(10);
    const missing = crypto.randomUUID();
    const controller = t.controller;
    await controller.announceFiles({
      deviceId: t.other.deviceId,
      files: [
        { id: t.id, name: 'file.bin', size: 10, type: '' },
        { id: missing, name: 'lost.bin', size: 5, type: '' },
      ],
    });
    // Listed at once, before anything is uploaded.
    expect((await shareHistoryItem.getValue()).map((e) => [e.id, e.status])).toEqual([
      [missing, 'waiting'],
      [t.id, 'waiting'],
    ]);
    await controller.handOverFiles([t.id, missing]);
    await t.settle();
    expect(await t.entry()).toMatchObject({ status: 'sent' });
    expect((await shareHistoryItem.getValue()).find((e) => e.id === missing)).toMatchObject({
      status: 'failed',
      noFile: true,
    });
  });

  it('refuses files for a device that doesn’t take them', async () => {
    const t = await sending(10);
    await devicesItem.setValue([]);
    await expect(
      t.controller.announceFiles({ deviceId: t.other.deviceId, files: [{ id: t.id, name: 'x', size: 1, type: '' }] }),
    ).rejects.toThrow('doesn’t accept files');
    expect(await shareHistoryItem.getValue()).toEqual([]);
  });
});

describe('cancelling a file send', () => {
  it('deletes a sent file the other device hasn’t fetched from the server', async () => {
    const t = await sending(10);
    const before = await t.used();
    await t.send();
    const { blobId } = await t.entry();
    expect(blobId).toBeDefined();
    expect(await t.used()).toBeGreaterThan(before);

    await t.handlers.cancelFileSend({ type: 'cancelFileSend', id: t.id });
    expect(await t.entry()).toMatchObject({ status: 'cancelled' });
    expect(await t.used()).toBe(before);
    const read = await t.other.client.getBlobChunk(blobId!, 0).catch((e: unknown) => e);
    expect(read).toBeInstanceOf(ApiError);
    expect((read as ApiError).status).toBe(404);
  });

  it('stops an upload under way, and deletes what it uploaded', async () => {
    const t = await sending(10 * FILE_CHUNK_LEN);
    const before = await t.used();
    let cancelling: Promise<unknown> | undefined;
    // Chunks after the first go once the cancel is through, so the upload meets it there.
    const put = watchUploads(async (i) => {
      if (i > 0) await (cancelling ??= t.handlers.cancelFileSend({ type: 'cancelFileSend', id: t.id }));
      return false;
    });
    await t.send();
    await cancelling;
    await t.settle();
    // Only those already on their way when it was cancelled.
    expect([...put].sort((x, y) => x - y)).toEqual([0, 1, 2, 3]);
    expect(await t.entry()).toMatchObject({ status: 'cancelled' });
    expect(await uploadState(t.id)).toBeUndefined();
    expect(await t.used()).toBe(before);
  });

  it('cancels a send queued after the network failed, and its unfinished upload', async () => {
    const t = await sending(2 * FILE_CHUNK_LEN);
    const before = await t.used();
    watchUploads((i) => i === 1);
    await t.send();
    expect(await t.entry()).toMatchObject({ status: 'queued' });
    expect(await t.used()).toBeGreaterThan(before);
    await t.handlers.cancelFileSend({ type: 'cancelFileSend', id: t.id });
    expect(await t.entry()).toMatchObject({ status: 'cancelled' });
    expect(await t.used()).toBe(before);
  });
});

describe('sending a file from the background', () => {
  it('carries on a send cut off by the network where it got to, after a sync, then waits for Retry', async () => {
    const login = uniqueLogin();
    const controller = new Controller('firefox');
    await controller.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Laptop' });
    await setLimits(login, { max_file_bytes: 4 * FILE_CHUNK_LEN });
    const other = await addDevice({ login });
    await devicesItem.setValue([
      { id: other.deviceId, name: 'Phone', browser: 'firefox', receivesFiles: true, last_seen: 0, current: false },
    ]);
    const data = new Uint8Array(3 * FILE_CHUNK_LEN - 7).fill(7);
    const [id] = await addToOutbox([new File([data], 'big.bin')]);
    const handlers = controller.handlers();
    const files = (controller as unknown as { files: { uploads: Promise<void>; resumeFileSends(): Promise<void> } })
      .files;
    const entry = async () => (await shareHistoryItem.getValue()).find((e) => e.id === id)!;

    // Cut off at the third chunk: queued, to carry on by itself.
    watchUploads((i) => i === 2);
    await handlers.sendFiles({ type: 'sendFiles', deviceId: other.deviceId, fileIds: [id!] });
    await files.uploads;
    expect(await entry()).toMatchObject({
      status: 'queued',
      error: 'Couldn’t reach the server',
      tries: 1,
      sentBytes: 2 * FILE_CHUNK_LEN,
    });
    expect(await uploadState(id!)).toMatchObject({ sent: 2 });

    // Still failing after each sync: after a few tries it waits for Retry.
    for (let tries = 2; tries <= 5; tries++) {
      await files.resumeFileSends();
      await files.uploads;
      expect(await entry()).toMatchObject(tries < 5 ? { status: 'queued', tries } : { status: 'failed' });
    }

    vi.restoreAllMocks();
    const put = watchUploads(() => false);
    await handlers.sendFiles({ type: 'sendFiles', deviceId: other.deviceId, fileIds: [id!] });
    await files.uploads;
    expect(put).toEqual([2]);
    expect(await entry()).toMatchObject({ status: 'sent', sentBytes: data.length });
    // Done with: the file and its upload state go.
    expect(await uploadState(id!)).toBeUndefined();
  });

  it('carries on by itself once a sync gets through', async () => {
    const login = uniqueLogin();
    const controller = new Controller('firefox');
    await controller.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Laptop' });
    const other = await addDevice({ login });
    await devicesItem.setValue([
      { id: other.deviceId, name: 'Phone', browser: 'firefox', receivesFiles: true, last_seen: 0, current: false },
    ]);
    const [id] = await addToOutbox([new File(['hello'], 'small.txt')]);
    const internals = controller as unknown as { files: { uploads: Promise<void> }; afterSync(): Promise<void> };
    let offline = true;
    watchUploads(() => offline);
    await controller.handlers().sendFiles({ type: 'sendFiles', deviceId: other.deviceId, fileIds: [id!] });
    await internals.files.uploads;
    offline = false;
    await internals.afterSync();
    await internals.files.uploads;
    expect((await shareHistoryItem.getValue()).find((e) => e.id === id)).toMatchObject({ status: 'sent' });
  });
});
