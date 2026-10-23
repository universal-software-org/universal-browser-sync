import { describe, expect, it } from 'vitest';

import { CommandProcessor, type OpenTabCommand, encryptCommand, parseOpenTab, sendTab } from '@/sync/commands';

import { type TestDevice, addDevice, memoryItem, signupDevice } from './helpers';

function receiver(device: TestDevice) {
  const opened: OpenTabCommand[] = [];
  const processor = new CommandProcessor({
    api: device.client,
    key: device.key,
    deviceId: device.deviceId,
    seen: memoryItem<string[]>([]),
    openTab: async (c) => void opened.push(c),
  });
  return { opened, processor };
}

const sender = (d: TestDevice) => ({ deviceId: d.deviceId, deviceName: 'Phone' });

describe('send tab through the real server', () => {
  it('delivers, opens once and acknowledges', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    await sendTab(a.client, a.key, sender(a), b.deviceId, { url: 'https://example.com/article', title: 'Article' });

    const { opened, processor } = receiver(b);
    expect(await processor.process()).toEqual({ opened: 1, rejected: 0 });
    expect(opened).toEqual([
      expect.objectContaining({
        url: 'https://example.com/article',
        title: 'Article',
        senderName: 'Phone',
        senderDeviceId: a.deviceId,
      }),
    ]);
    expect(await b.client.commands()).toEqual([]);
    expect(await processor.process()).toEqual({ opened: 0, rejected: 0 });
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
    expect(await processor.process()).toEqual({ opened: 1, rejected: 1 });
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
    expect(await processor.process()).toEqual({ opened: 0, rejected: 1 });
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
