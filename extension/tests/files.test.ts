import { beforeAll, describe, expect, it } from 'vitest';

import { ApiError } from '@/api/client';
import { addToOutbox, inboxFile, outboxEntry, pruneOutbox } from '@/lib/file-store';
import type { PendingFile } from '@/lib/storage';
import { CommandProcessor, type FileCommand } from '@/sync/commands';
import { FILE_CHUNK_LEN, type FileApi, chunkRetry, dropBlob } from '@/sync/chunk-transfer';
import { sanitizeFilename } from '@/sync/filename';
import { FileReceiver, MAX_SAVE_ATTEMPTS, type UploadState, sendFile } from '@/sync/files';

import { type TestDevice, addDevice, memoryItem, setLimits, signupDevice } from './helpers';

const sender = (d: TestDevice) => ({ deviceId: d.deviceId, deviceName: 'Laptop' });

function bytes(n: number): Uint8Array {
  const out = new Uint8Array(n);
  for (let i = 0; i < n; i++) out[i] = (i * 7 + 3) % 251;
  return out;
}

const outgoing = (data: Uint8Array, name = 'report.pdf') => ({
  blob: new Blob([data as Uint8Array<ArrayBuffer>]),
  name,
  type: 'application/pdf',
});

/** A receiving device: commands go to its file inbox, and saving records each file's bytes. */
function receiver(
  device: TestDevice,
  opts: { enabled?: boolean; api?: FileApi; failSave?: boolean; keep?: boolean } = {},
) {
  const pending = memoryItem<PendingFile[]>([]);
  const saved: { command: FileCommand; data: Uint8Array }[] = [];
  const outcomes: string[] = [];
  const files = new FileReceiver({
    api: opts.api ?? device.client,
    key: device.key,
    deviceId: device.deviceId,
    pending,
    enabled: async () => opts.enabled ?? true,
    save: async (command, chunks) => {
      if (opts.failSave) throw new Error('disk full');
      const file = await inboxFile(command.id, chunks, command.mime);
      saved.push({ command, data: new Uint8Array(await file!.arrayBuffer()) });
      if (opts.keep) return 'kept';
    },
    outcome: async (_, status) => void outcomes.push(status),
  });
  const commands = new CommandProcessor({
    api: device.client,
    key: device.key,
    deviceId: device.deviceId,
    seen: memoryItem<string[]>([]),
    openTab: async () => {},
    receiveFile: (_, sealed) => files.add(sealed),
    dropReplayedFile: async (command) => {
      if (!(await files.holds(command.blobId))) await dropBlob(device.client, command.blobId);
    },
    sendReceipt: async () => {},
    onReceipt: async () => {},
  });
  return { pending, saved, outcomes, files, commands };
}

/** `device`'s client, recording the blobs it reads, and failing as offline when told to. */
function watched(device: TestDevice) {
  const fetched: string[] = [];
  let online = true;
  const c = device.client;
  const api: FileApi = {
    createBlob: (t, size) => c.createBlob(t, size),
    putBlobChunk: (id, i, sealed) => c.putBlobChunk(id, i, sealed),
    getBlobChunk: (id, i) => {
      fetched.push(id);
      return online ? c.getBlobChunk(id, i) : Promise.reject(new TypeError('Failed to fetch'));
    },
    deleteBlob: (id) => c.deleteBlob(id),
    sendCommand: (t, payload) => c.sendCommand(t, payload),
  };
  return { api, fetched, setOnline: (v: boolean) => (online = v) };
}

/** Fails each call `failures` times first: offline, then with a server error, by turns. */
function flaky<A extends unknown[], T>(call: (...args: A) => Promise<T>, failures: number) {
  let failed = 0;
  return (...args: A): Promise<T> => {
    if (failed >= failures) return call(...args);
    failed += 1;
    return Promise.reject(failed % 2 ? new TypeError('Failed to fetch') : new ApiError(503, 'busy', ''));
  };
}

describe('sending files through the real server', () => {
  beforeAll(() => {
    chunkRetry.delaysMs = [0, 0, 0, 0];
  });

  it('delivers a file of several chunks, and deletes it from the server once saved', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await setLimits(a.login, { max_file_bytes: 4 * FILE_CHUNK_LEN });
    const data = bytes(2 * FILE_CHUNK_LEN + 123);
    const progress: number[] = [];
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(data), {
      onProgress: (n) => void progress.push(n),
    });
    // At the start, then after each chunk, in whatever order they finish: it only grows.
    expect(progress).toHaveLength(4);
    expect(progress[0]).toBe(0);
    expect(progress.at(-1)).toBe(data.length);
    expect([...progress].sort((x, y) => x - y)).toEqual(progress);

    const r = receiver(b);
    expect(await r.commands.process()).toMatchObject({ files: 1, rejected: 0 });
    expect(await r.pending.getValue()).toHaveLength(1);
    // Only the sealed command is kept until the file is saved.
    expect(atob((await r.pending.getValue())[0]!.payload)).not.toContain('report.pdf');

    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(r.saved).toHaveLength(1);
    expect(r.saved[0]!.command).toMatchObject({ name: 'report.pdf', size: data.length, senderName: 'Laptop' });
    expect(r.saved[0]!.data).toEqual(data);
    expect(r.outcomes).toEqual(['saved']);
    expect(await r.pending.getValue()).toEqual([]);
    // Gone from the server, and from the inbox.
    const blobId = r.saved[0]!.command.blobId;
    expect(await b.client.getBlobChunk(blobId, 0).catch((e: unknown) => (e as ApiError).status)).toBe(404);
    expect(await inboxFile(r.saved[0]!.command.id, 3, '')).toBeNull();
  });

  it('leaves a file it keeps in the inbox, for a page to save, and still deletes it from the server', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const data = bytes(1000);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(data));
    const r = receiver(b, { keep: true });
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(await r.pending.getValue()).toEqual([]);
    expect(r.outcomes).toEqual(['received']);
    const { id, blobId } = r.saved[0]!.command;
    expect(await b.client.getBlobChunk(blobId, 0).catch((e: unknown) => (e as ApiError).status)).toBe(404);
    const kept = await inboxFile(id, 1, '');
    expect(new Uint8Array(await kept!.arrayBuffer())).toEqual(data);
  });

  it('sends an empty file', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(new Uint8Array(0), 'empty.txt'));
    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toMatchObject({ saved: 1 });
    expect(r.saved[0]!.data).toEqual(new Uint8Array(0));
  });

  it('refuses a file over the account’s limit before uploading any of it', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await setLimits(a.login, { max_file_bytes: 1000 });
    const err = await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(bytes(1001))).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).code).toBe('file_too_large');
    // Nothing reached the other device.
    expect(await receiver(b).commands.process()).toMatchObject({ files: 0 });
  });

  it('refuses files while receiving is off, deleting them unread', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(bytes(10)));
    const { api, fetched } = watched(b);
    const r = receiver(b, { enabled: false, api });
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 0, dropped: 1, waiting: 0 });
    expect(r.outcomes).toEqual(['refused']);
    expect(fetched).toEqual([]);
    expect(await r.pending.getValue()).toEqual([]);
  });

  it('keeps a file while offline, and drops one gone from the server', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(bytes(10)));
    const { api, fetched, setOnline } = watched(b);
    const r = receiver(b, { api });
    await r.commands.process();
    setOnline(false);
    expect(await r.files.process()).toEqual({ saved: 0, dropped: 0, waiting: 1 });
    expect(await r.pending.getValue()).toHaveLength(1);

    // Meanwhile the sender deletes it (as when the blob expires, or the sender is removed).
    await a.client.deleteBlob(fetched[0]!);
    setOnline(true);
    expect(await r.files.process()).toEqual({ saved: 0, dropped: 1, waiting: 0 });
    expect(await r.pending.getValue()).toEqual([]);
  });

  it('retries a file that fails to save, then gives up on it', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(bytes(10)));
    const r = receiver(b, { failSave: true });
    await r.commands.process();
    for (let i = 1; i < MAX_SAVE_ATTEMPTS; i++) {
      expect(await r.files.process()).toEqual({ saved: 0, dropped: 0, waiting: 1 });
      expect((await r.pending.getValue())[0]!.attempts).toBe(i);
    }
    expect(r.outcomes).toEqual([]);
    expect(await r.files.process()).toEqual({ saved: 0, dropped: 1, waiting: 0 });
    expect(r.outcomes).toEqual(['failed']);
    expect(await r.pending.getValue()).toEqual([]);
  });

  it('tries a chunk again when the network or server fails on the way, both ways', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await setLimits(a.login, { max_file_bytes: 4 * FILE_CHUNK_LEN });
    const data = bytes(2 * FILE_CHUNK_LEN + 5);
    const up = watched(a).api;
    up.putBlobChunk = flaky(up.putBlobChunk, chunkRetry.delaysMs.length);
    await sendFile(up, a.key, sender(a), b.deviceId, outgoing(data));

    const down = watched(b).api;
    down.getBlobChunk = flaky(down.getBlobChunk, 3);
    const r = receiver(b, { api: down });
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(r.saved[0]!.data).toEqual(data);
  });

  it('counts the last chunk sent when only its answer was lost', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const { api } = watched(a);
    let lost = false;
    api.putBlobChunk = async (id, i, sealed) => {
      const done = await a.client.putBlobChunk(id, i, sealed);
      if (!lost) {
        lost = true;
        throw new TypeError('Failed to fetch');
      }
      return done;
    };
    await sendFile(api, a.key, sender(a), b.deviceId, outgoing(bytes(10)));
    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
  });

  it('gives up on a chunk that keeps failing, or fails for good, and deletes the blob', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    for (const [failure, tries] of [
      [new TypeError('Failed to fetch'), chunkRetry.delaysMs.length + 1],
      [new ApiError(413, 'too_large', 'too large'), 1],
      [new ApiError(507, 'server_full', 'the server is out of storage space'), 1],
    ] as const) {
      const { api } = watched(a);
      let blobId = '';
      let tried = 0;
      api.putBlobChunk = (id) => {
        blobId = id;
        tried += 1;
        return Promise.reject(failure);
      };
      await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(bytes(10)))).rejects.toBe(failure);
      expect(tried).toBe(tries);
      expect(await b.client.getBlobChunk(blobId, 0).catch((e: unknown) => (e as ApiError).status)).toBe(404);
    }
  });

  it('carries on a send cut off by the network where it got to, keeping its blob meanwhile', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await setLimits(a.login, { max_file_bytes: 4 * FILE_CHUNK_LEN });
    const data = bytes(3 * FILE_CHUNK_LEN - 7);
    let saved: UploadState | undefined;
    const saveState = async (state: UploadState) => void (saved = state);

    const { api } = watched(a);
    const put: number[] = [];
    api.putBlobChunk = (id, i, sealed) => {
      put.push(i);
      return i === 2 ? Promise.reject(new TypeError('Failed to fetch')) : a.client.putBlobChunk(id, i, sealed);
    };
    await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { saveState })).rejects.toThrow(
      'Failed to fetch',
    );
    expect(saved).toMatchObject({ deviceId: b.deviceId, sent: 2 });
    const firstBlob = saved!.blobId;

    put.length = 0;
    api.putBlobChunk = (id, i, sealed) => {
      put.push(i);
      return a.client.putBlobChunk(id, i, sealed);
    };
    const progress: number[] = [];
    await sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), {
      resume: saved,
      saveState,
      onProgress: (n) => void progress.push(n),
    });
    expect(put).toEqual([2]);
    expect(progress).toEqual([2 * FILE_CHUNK_LEN, data.length]);

    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(r.saved[0]!.command.blobId).toBe(firstBlob);
    expect(r.saved[0]!.data).toEqual(data);
  });

  it('starts a send again when the server no longer has its blob, or it was for another device', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const c = await addDevice(a);
    let saved: UploadState | undefined;
    const saveState = async (state: UploadState) => void (saved = state);
    const data = bytes(10);
    const { api } = watched(a);
    api.sendCommand = () => Promise.reject(new TypeError('Failed to fetch'));
    await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { saveState })).rejects.toThrow();
    const cutOff = saved!;
    expect(cutOff.sent).toBe(1);

    // To another device: a new blob, and the old one is left alone.
    await sendFile(a.client, a.key, sender(a), c.deviceId, outgoing(data), { resume: cutOff, saveState });
    expect(saved!.blobId).not.toBe(cutOff.blobId);
    expect(saved!.deviceId).toBe(c.deviceId);

    // Gone from the server (as an hour after it was made, unfinished).
    await a.client.deleteBlob(cutOff.blobId);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(data), { resume: cutOff, saveState });
    expect(saved!.blobId).not.toBe(cutOff.blobId);
    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(r.saved[0]!.data).toEqual(data);
  });

  it('sends only the command again when every chunk was in', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    let saved: UploadState | undefined;
    const saveState = async (state: UploadState) => void (saved = state);
    const data = bytes(10);
    const { api } = watched(a);
    const sendCommand = api.sendCommand;
    api.sendCommand = () => Promise.reject(new TypeError('Failed to fetch'));
    await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { saveState })).rejects.toThrow();
    api.sendCommand = sendCommand;
    await sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { resume: saved, saveState });
    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(r.saved[0]!.data).toEqual(data);
  });

  it('sends the same command again when only its answer was lost, so the file is saved once', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    let saved: UploadState | undefined;
    const saveState = async (state: UploadState) => void (saved = state);
    const data = bytes(10);
    const { api } = watched(a);
    const sendCommand = api.sendCommand;
    // The command reaches the server, the answer doesn't reach this device.
    api.sendCommand = async (t, payload) => {
      await sendCommand(t, payload);
      throw new TypeError('Failed to fetch');
    };
    await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { saveState })).rejects.toThrow();
    api.sendCommand = sendCommand;
    await sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { resume: saved, saveState });
    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(r.saved).toHaveLength(1);
  });

  it('does not send a file twice when its command arrived, was acted on, and only the answer was lost', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    let saved: UploadState | undefined;
    const saveState = async (state: UploadState) => void (saved = state);
    const data = bytes(10);
    const { api } = watched(a);
    const blobs: string[] = [];
    const createBlob = api.createBlob;
    api.createBlob = async (t, size) => {
      const blob = await createBlob(t, size);
      blobs.push(blob.id);
      return blob;
    };
    const sendCommand = api.sendCommand;
    api.sendCommand = async (t, payload) => {
      await sendCommand(t, payload);
      throw new TypeError('Failed to fetch');
    };
    await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { saveState })).rejects.toThrow();
    api.sendCommand = sendCommand;
    // The target saves the file and deletes it from the server before the sender tries again.
    const r = receiver(b);
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    // The blob is gone, so the sender starts the upload again; its command repeats the first's ID.
    await sendFile(api, a.key, sender(a), b.deviceId, outgoing(data), { resume: saved, saveState });
    await r.commands.process();
    await r.files.process();
    expect(r.saved).toHaveLength(1);
    // The upload made again is deleted too, though nobody will download it.
    expect(blobs).toHaveLength(2);
    for (const id of blobs) {
      expect(await b.client.getBlobChunk(id, 0).catch((e: unknown) => (e as ApiError).status)).toBe(404);
    }
  });

  it('never saves a chunk that was changed or moved on the way, and gives up on the file', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const data = bytes(FILE_CHUNK_LEN + 5);
    for (const tamper of ['flip', 'swap'] as const) {
      await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(data, `${tamper}.bin`));
      const api: FileApi = {
        createBlob: (t, size) => b.client.createBlob(t, size),
        putBlobChunk: (id, i, sealed) => b.client.putBlobChunk(id, i, sealed),
        sendCommand: (t, payload) => b.client.sendCommand(t, payload),
        getBlobChunk: async (id, i) => {
          if (tamper === 'swap') return b.client.getBlobChunk(id, 1 - i);
          const sealed = await b.client.getBlobChunk(id, i);
          const copy = sealed.slice();
          copy[copy.length >> 1] = ~copy[copy.length >> 1]! & 0xff;
          return copy;
        },
        deleteBlob: (id) => b.client.deleteBlob(id),
      };
      const r = receiver(b, { api });
      await r.commands.process();
      for (let i = 0; i < 5; i++) await r.files.process();
      expect(r.saved).toEqual([]);
      expect(r.outcomes).toEqual(['failed']);
      expect(await r.pending.getValue()).toEqual([]);
    }
  });

  it('deletes the blob when sending the command fails', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    let blobId = '';
    const { api } = watched(a);
    const createBlob = api.createBlob;
    api.createBlob = async (t, size) => {
      const blob = await createBlob(t, size);
      blobId = blob.id;
      return blob;
    };
    api.sendCommand = () => Promise.reject(new Error('refused'));
    await expect(sendFile(api, a.key, sender(a), b.deviceId, outgoing(bytes(10)))).rejects.toThrow('refused');
    expect(await b.client.getBlobChunk(blobId, 0).catch((e: unknown) => (e as ApiError).status)).toBe(404);
  });

  it('resumes an interrupted receive without re-fetching chunks already stored in the inbox', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const data = bytes(FILE_CHUNK_LEN * 2 + 123);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(data, 'resume.bin'));

    const fetched: number[] = [];
    let failChunk2 = true;
    const api: FileApi = {
      createBlob: (t, size) => b.client.createBlob(t, size),
      putBlobChunk: (id, i, sealed) => b.client.putBlobChunk(id, i, sealed),
      sendCommand: (t, payload) => b.client.sendCommand(t, payload),
      deleteBlob: (id) => b.client.deleteBlob(id),
      getBlobChunk: async (id, i) => {
        if (i === 2 && failChunk2) {
          throw new TypeError('Failed to fetch');
        }
        fetched.push(i);
        return b.client.getBlobChunk(id, i);
      },
    };
    const r = receiver(b, { api });
    await r.commands.process();
    // First attempt saves chunks 0 and 1, then drops offline on chunk 2.
    expect(await r.files.process()).toEqual({ saved: 0, dropped: 0, waiting: 1 });
    expect(fetched.sort()).toEqual([0, 1]);

    // Second attempt fetches only chunk 2 and saves the exact file.
    failChunk2 = false;
    fetched.length = 0;
    expect(await r.files.process()).toEqual({ saved: 1, dropped: 0, waiting: 0 });
    expect(fetched).toEqual([2]);
    expect(r.saved).toHaveLength(1);
    expect(r.saved[0]!.data).toEqual(data);
    expect(r.outcomes).toEqual(['saved']);
  });

  it('fails immediately on QuotaExceededError without retrying five times', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendFile(a.client, a.key, sender(a), b.deviceId, outgoing(bytes(1024), 'quota.bin'));

    let fetches = 0;
    const api: FileApi = {
      createBlob: (t, size) => b.client.createBlob(t, size),
      putBlobChunk: (id, i, sealed) => b.client.putBlobChunk(id, i, sealed),
      sendCommand: (t, payload) => b.client.sendCommand(t, payload),
      deleteBlob: (id) => b.client.deleteBlob(id),
      getBlobChunk: async () => {
        fetches += 1;
        throw new DOMException('The quota has been exceeded.', 'QuotaExceededError');
      },
    };
    const r = receiver(b, { api });
    await r.commands.process();
    expect(await r.files.process()).toEqual({ saved: 0, dropped: 1, waiting: 0 });
    expect(fetches).toBe(1);
    expect(r.outcomes).toEqual(['failed']);
    expect(await r.pending.getValue()).toEqual([]);
  });
});

describe('the outbox', () => {
  it('prunes only files nothing wants that are older than the hand-over', async () => {
    const file = (name: string) => new File(['x'], name);
    const [kept, old] = await addToOutbox([file('kept'), file('old')]);
    await new Promise((resolve) => setTimeout(resolve, 5));
    const [fresh] = await addToOutbox([file('fresh')]);
    // `fresh` was put there at the cut-off, so it stays, even unwanted.
    expect(await pruneOutbox((await outboxEntry(fresh!))!.added, (id) => id === kept)).toBe(1);
    expect(await outboxEntry(kept!)).toBeDefined();
    expect(await outboxEntry(old!)).toBeUndefined();
    expect(await outboxEntry(fresh!)).toBeDefined();
  });
});

describe('sanitizeFilename', () => {
  it.each([
    ['report.pdf', 'report.pdf'],
    ['../../etc/passwd', 'passwd'],
    ['C:\\Users\\me\\a.txt', 'a.txt'],
    ['dir/', 'file'],
    ['a:b?.txt', 'a_b_.txt'],
    ['.bashrc', 'bashrc'],
    ['name. ', 'name'],
    ['a\u0000b\nc.txt', 'a_b_c.txt'],
    ['report_\u202efdp.exe', 'report_fdp.exe'],
    ['CON', '_CON'],
    ['nul.txt', '_nul.txt'],
    ['...', 'file'],
    ['', 'file'],
  ])('%j → %j', (input, expected) => {
    expect(sanitizeFilename(input)).toBe(expected);
  });

  it('shortens long names, keeping the extension', () => {
    const name = sanitizeFilename(`${'x'.repeat(300)}.tar.gz`);
    expect(name).toHaveLength(120);
    expect(name.endsWith('.gz')).toBe(true);
  });
});
