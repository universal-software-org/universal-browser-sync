// The background's side of sending files: the outbox, the history, and carrying on a cut-off send.
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

import { Controller } from '@/background/controller';
import { addToOutbox, uploadState } from '@/lib/file-store';
import { devicesItem, shareHistoryItem } from '@/lib/storage';
import { FILE_CHUNK_LEN, chunkRetry } from '@/sync/files';

import { PASSPHRASE, addDevice, serverUrl, setLimits, uniqueLogin } from './helpers';

beforeAll(() => {
  chunkRetry.delaysMs = [0, 0, 0, 0];
});

afterEach(() => {
  vi.restoreAllMocks();
});

/** The chunk indices `fetch` was asked to upload, failing those `fail` says to as offline. */
function watchUploads(fail: (index: number) => boolean) {
  const put: number[] = [];
  const real = globalThis.fetch;
  vi.spyOn(globalThis, 'fetch').mockImplementation((input, init) => {
    const url = input instanceof Request ? input.url : String(input);
    const chunk = /\/chunks\/(\d+)$/.exec(url);
    if (chunk && (init?.method ?? (input instanceof Request ? input.method : 'GET')) === 'PUT') {
      const index = Number(chunk[1]);
      put.push(index);
      if (fail(index)) return Promise.reject(new TypeError('Failed to fetch'));
    }
    return real(input, init);
  });
  return put;
}

describe('sending a file from the background', () => {
  it('carries on a send cut off by the network where it got to, on Retry', async () => {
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
    const settle = () => (controller as unknown as { uploads: Promise<void> }).uploads;

    let put = watchUploads((i) => i === 2);
    await handlers.sendFiles({ type: 'sendFiles', deviceId: other.deviceId, fileIds: [id!] });
    await settle();
    const [failed] = await shareHistoryItem.getValue();
    expect(failed).toMatchObject({
      id,
      status: 'failed',
      error: 'Couldn’t reach the server',
      sentBytes: 2 * FILE_CHUNK_LEN,
    });
    expect(await uploadState(id!)).toMatchObject({ sent: 2 });

    vi.restoreAllMocks();
    put = watchUploads(() => false);
    await handlers.sendFiles({ type: 'sendFiles', deviceId: other.deviceId, fileIds: [id!] });
    await settle();
    expect(put).toEqual([2]);
    const [sent] = await shareHistoryItem.getValue();
    expect(sent).toMatchObject({ id, status: 'sent', sentBytes: data.length });
    // Done with: the file and its upload state go.
    expect(await uploadState(id!)).toBeUndefined();
  });
});
