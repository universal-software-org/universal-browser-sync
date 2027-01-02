import { describe, expect, it } from 'vitest';

import {
  COMMANDS_COLLECTION,
  COMMAND_SCHEMA,
  CommandProcessor,
  MAX_FILE_BYTES,
  type OpenTabCommand,
  type ReceiptCommand,
  buildReceipt,
  buildTabCommand,
  encryptCommand,
  parseFile,
  parseOpenTab,
  parseReceipt,
  sendTab,
} from '@/sync/commands';

import commandVectors from '../../docs/command-vectors.json';

import { ApiError } from '@/api/client';
import type { QueuedCommand } from '@/lib/storage';
import { QUEUE_MAX_AGE_MS, QUEUE_MAX_ITEMS, SendQueue, sendOrQueue } from '@/sync/send-queue';

import { type TestDevice, addDevice, memoryItem, signupDevice } from './helpers';

/** A device's command processor, sending its receipts straight to the server. */
function receiver(device: TestDevice) {
  const opened: OpenTabCommand[] = [];
  const receipts: ReceiptCommand[] = [];
  const processor = new CommandProcessor({
    api: device.client,
    key: device.key,
    deviceId: device.deviceId,
    seen: memoryItem<string[]>([]),
    openTab: async (c) => void opened.push(c),
    receiveFile: async () => {},
    sendReceipt: async (c, status) => {
      await device.client.sendCommand(
        c.senderDeviceId,
        buildReceipt(device.key, sender(device), c.senderDeviceId, c.id, status),
      );
    },
    onReceipt: async (r) => void receipts.push(r),
  });
  return { opened, receipts, processor };
}

const sender = (d: TestDevice) => ({ deviceId: d.deviceId, deviceName: 'Phone' });

describe('receipts through the real server', () => {
  it('tells the sender a tab was opened, and never answers a receipt', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const id = await sendTab(a.client, a.key, sender(a), b.deviceId, { url: 'https://example.com/r', title: 'R' });
    expect(await receiver(b).processor.process()).toMatchObject({ opened: 1 });

    const fromA = receiver(a);
    expect(await fromA.processor.process()).toEqual({ opened: 0, files: 0, receipts: 1, rejected: 0 });
    expect(fromA.receipts).toEqual([
      expect.objectContaining({ kind: 'receipt', ref: id, status: 'opened', senderDeviceId: b.deviceId }),
    ]);
    // Handling the receipt sent nothing back.
    expect(await b.client.commands()).toEqual([]);
  });

  it('validates receipts', () => {
    const now = Date.now();
    const ok = {
      kind: 'receipt',
      id: 'r1',
      ref: 'c1',
      status: 'saved',
      senderDeviceId: 'd',
      senderName: 'B',
      sent: now,
    };
    expect(parseReceipt(ok, now)).toMatchObject({ ref: 'c1', status: 'saved' });
    expect(parseReceipt({ ...ok, status: 'deleted' }, now)).toBeNull();
    expect(parseReceipt({ ...ok, ref: '' }, now)).toBeNull();
    expect(parseReceipt({ ...ok, sent: now - 30 * 24 * 3600 * 1000 }, now)).toBeNull();
    expect(parseReceipt({ ...ok, kind: 'openTab' }, now)).toBeNull();
  });
});

describe('send tab through the real server', () => {
  it('delivers, opens once and acknowledges', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendTab(a.client, a.key, sender(a), b.deviceId, { url: 'https://example.com/article', title: 'Article' });

    const { opened, processor } = receiver(b);
    expect(await processor.process()).toEqual({ opened: 1, files: 0, receipts: 0, rejected: 0 });
    expect(opened).toEqual([
      expect.objectContaining({
        url: 'https://example.com/article',
        title: 'Article',
        senderName: 'Phone',
        senderDeviceId: a.deviceId,
      }),
    ]);
    expect(await b.client.commands()).toEqual([]);
    expect(await processor.process()).toEqual({ opened: 0, files: 0, receipts: 0, rejected: 0 });
  });

  it('ignores a replayed command', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const command: OpenTabCommand = {
      kind: 'openTab',
      id: 'fixed-id',
      url: 'https://example.com/',
      title: 'x',
      senderDeviceId: a.deviceId,
      senderName: 'A',
      sent: Date.now(),
    };
    const ciphertext = encryptCommand(a.key, b.deviceId, command);
    // A malicious server (or network replay) delivers the same ciphertext twice.
    await a.client.sendCommand(b.deviceId, ciphertext);
    await a.client.sendCommand(b.deviceId, ciphertext);

    const { opened, processor } = receiver(b);
    expect(await processor.process()).toEqual({ opened: 1, files: 0, receipts: 0, rejected: 1 });
    expect(opened).toHaveLength(1);
    expect(await b.client.commands()).toEqual([]);
  });

  it('rejects a command encrypted for a different device', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const c = await addDevice(a);
    // Encrypted for C, but delivered to B: B must not open it.
    const forC = encryptCommand(a.key, c.deviceId, {
      kind: 'openTab',
      id: 'for-c',
      url: 'https://example.com/',
      title: 'x',
      senderDeviceId: a.deviceId,
      senderName: 'A',
      sent: Date.now(),
    });
    await a.client.sendCommand(b.deviceId, forC);
    const { opened, processor } = receiver(b);
    expect(await processor.process()).toEqual({ opened: 0, files: 0, receipts: 0, rejected: 1 });
    expect(opened).toEqual([]);
    expect(await b.client.commands()).toEqual([]); // acknowledged, so it doesn't loop
  });

  it('refuses to send non-web URLs', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await expect(
      sendTab(a.client, a.key, sender(a), b.deviceId, { url: 'javascript:alert(1)', title: 'x' }),
    ).rejects.toThrow(/http/);
  });
});

describe('parseOpenTab', () => {
  const now = 1_700_000_000_000;
  const valid = {
    kind: 'openTab',
    id: 'abc',
    url: 'https://ok.example/',
    title: 't',
    senderDeviceId: 'd',
    senderName: 'n',
    sent: now,
  };

  it('keeps a missing title, which is the URL, within the title limit', () => {
    const url = `https://ok.example/${'a'.repeat(3000)}`;
    const { title: _, ...untitled } = valid;
    expect(parseOpenTab({ ...untitled, url }, now)?.title).toHaveLength(300);
  });

  it('accepts a valid command', () => {
    expect(parseOpenTab(valid, now)).toEqual(valid);
  });

  it.each([
    ['unsafe URL', { ...valid, url: 'javascript:alert(1)' }],
    ['file URL', { ...valid, url: 'file:///etc/passwd' }],
    ['unknown kind', { ...valid, kind: 'runScript' }],
    ['missing id', { ...valid, id: '' }],
    ['too old', { ...valid, sent: now - 16 * 24 * 3600 * 1000 }],
    ['from the future', { ...valid, sent: now + 2 * 24 * 3600 * 1000 }],
    ['not an object', 'openTab'],
  ])('rejects %s', (_, data) => {
    expect(parseOpenTab(data, now)).toBeNull();
  });
});

describe('parseFile', () => {
  const now = 1_700_000_000_000;
  const valid = {
    kind: 'file',
    id: 'c1',
    blobId: 'b1',
    name: 'report.pdf',
    size: 1234,
    mime: 'application/pdf',
    key: btoa('k'.repeat(32)),
    senderDeviceId: 'd1',
    senderName: 'Laptop',
    sent: now,
  };

  it('accepts a well-formed file command', () => {
    expect(parseFile(valid, now)).toEqual(valid);
    expect(parseFile({ ...valid, size: 0 }, now)).toMatchObject({ size: 0 });
    expect(parseFile({ ...valid, size: MAX_FILE_BYTES }, now)).not.toBeNull();
  });

  it.each([
    ['another kind', { kind: 'openTab' }],
    ['no blob', { blobId: '' }],
    ['no name', { name: '' }],
    ['a long name', { name: 'x'.repeat(256) }],
    ['a negative size', { size: -1 }],
    ['a fractional size', { size: 1.5 }],
    ['a size over any server’s limit', { size: MAX_FILE_BYTES + 1 }],
    ['a short key', { key: btoa('k'.repeat(16)) }],
    ['an old command', { sent: now - 16 * 24 * 3600 * 1000 }],
  ])('rejects %s', (_, change) => {
    expect(parseFile({ ...valid, ...change }, now)).toBeNull();
  });

  it('is not taken for a tab, nor a tab for a file', () => {
    expect(parseOpenTab(valid, now)).toBeNull();
    expect(parseFile({ kind: 'openTab', id: 'x', url: 'https://example.com/', title: 'x', sent: now }, now)).toBeNull();
  });
});

describe('send tab queue', () => {
  const online = { sendCommand: async () => 'x' };
  const offline = {
    sendCommand: async () => {
      throw new TypeError('Failed to fetch');
    },
  };

  it('queues while offline and delivers once, in order, when back', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const queue = new SendQueue(memoryItem<QueuedCommand[]>([]));
    const tab = (n: number) => ({ url: `https://example.com/${n}`, title: `T${n}` });

    expect(
      await sendOrQueue(offline, queue, b.deviceId, buildTabCommand(a.key, sender(a), b.deviceId, tab(1)).payload),
    ).toBe('queued');
    expect(
      await sendOrQueue(offline, queue, b.deviceId, buildTabCommand(a.key, sender(a), b.deviceId, tab(2)).payload),
    ).toBe('queued');
    expect(await queue.flush(offline)).toMatchObject({ sent: 0, remaining: 2 });

    expect(await queue.flush(a.client)).toEqual({ sent: 2, dropped: 0, remaining: 0 });
    const { opened, processor } = receiver(b);
    await processor.process();
    expect(opened.map((o) => o.url)).toEqual(['https://example.com/1', 'https://example.com/2']);
  });

  it('sends straight away when online, and does not queue server refusals', async () => {
    const a = await signupDevice();
    const queue = new SendQueue(memoryItem<QueuedCommand[]>([]));
    const tab = { url: 'https://example.com/', title: 'T' };
    expect(await sendOrQueue(online, queue, 'dev', buildTabCommand(a.key, sender(a), 'dev', tab).payload)).toBe('sent');
    const refused = { sendCommand: async () => Promise.reject(new ApiError(404, 'not_found', 'gone')) };
    await expect(
      sendOrQueue(refused, queue, 'dev', buildTabCommand(a.key, sender(a), 'dev', tab).payload),
    ).rejects.toThrow();
    expect(await queue.size()).toBe(0);
  });

  it('drops expired and refused items and caps the queue', async () => {
    const a = await signupDevice();
    let now = 1_000_000;
    const queue = new SendQueue(memoryItem<QueuedCommand[]>([]), () => now);
    const payload = new Uint8Array([1, 2, 3]);
    await queue.add('d1', payload);
    now += QUEUE_MAX_AGE_MS + 1;
    await queue.add('d2', payload);
    const refused = { sendCommand: async () => Promise.reject(new ApiError(404, 'not_found', 'gone')) };
    expect(await queue.flush(refused)).toEqual({ sent: 0, dropped: 2, remaining: 0 });

    for (let i = 0; i < QUEUE_MAX_ITEMS; i++) await queue.add('d', payload);
    await expect(queue.add('d', payload)).rejects.toThrow('Too many');
    expect(a).toBeDefined();
  });

  it('keeps items when the server is busy or failing, and drops one it refuses for good', async () => {
    const queue = new SendQueue(memoryItem<QueuedCommand[]>([]));
    await queue.add('d', new Uint8Array([1]));
    for (const status of [429, 500, 502, 503]) {
      const busy = { sendCommand: async () => Promise.reject(new ApiError(status, 'busy', 'later')) };
      expect(await queue.flush(busy)).toMatchObject({ sent: 0, dropped: 0, remaining: 1 });
    }
    // The target's queue is full: waiting won't change that.
    const full = { sendCommand: async () => Promise.reject(new ApiError(409, 'too_many_commands', 'full')) };
    expect(await queue.flush(full)).toEqual({ sent: 0, dropped: 1, remaining: 0 });
  });

  it('keeps items when signed out (401) so they are not lost', async () => {
    const queue = new SendQueue(memoryItem<QueuedCommand[]>([]));
    await queue.add('d', new Uint8Array([1]));
    const unauth = { sendCommand: async () => Promise.reject(new ApiError(401, 'unauthorized', 'no')) };
    expect(await queue.flush(unauth)).toMatchObject({ sent: 0, remaining: 1 });
  });
});

// `docs/command-vectors.json` is run by ubs_client::DeviceCommand too, checking wire parity.
describe('shared command vectors', () => {
  it('agrees with Rust on constants, every variant and round-trip JSON', () => {
    expect(COMMANDS_COLLECTION).toBe(commandVectors.collection);
    expect(COMMAND_SCHEMA).toBe(commandVectors.schema);

    const seen = new Set<string>();
    for (const raw of commandVectors.commands) {
      const parsed =
        raw.kind === 'openTab'
          ? parseOpenTab(raw, commandVectors.now)
          : raw.kind === 'file'
            ? parseFile(raw, commandVectors.now)
            : raw.kind === 'receipt'
              ? parseReceipt(raw, commandVectors.now)
              : null;
      expect(parsed, raw.kind).not.toBeNull();
      expect(JSON.parse(JSON.stringify(parsed)), raw.kind).toEqual(raw);
      seen.add(raw.kind);
    }
    expect(seen).toEqual(new Set(['openTab', 'file', 'receipt']));

    for (const status of commandVectors.receipt_statuses) {
      const raw = {
        kind: 'receipt',
        id: 'r-status',
        ref: 'cmd-tab-1',
        status,
        senderDeviceId: 'dev-receiver-1',
        senderName: 'Phone',
        sent: commandVectors.now,
      };
      expect(parseReceipt(raw, commandVectors.now), status).toEqual(raw);
    }
  });
});
