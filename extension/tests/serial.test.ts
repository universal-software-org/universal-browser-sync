import { describe, expect, it } from 'vitest';

import { KeyedSerial, Serial } from '@/lib/serial';

const gate = () => {
  let open!: () => void;
  const opened = new Promise<void>((resolve) => {
    open = resolve;
  });
  return { open, opened };
};

describe('Serial', () => {
  it('starts each call when the one before has finished', async () => {
    const serial = new Serial();
    const log: string[] = [];
    const first = gate();
    const a = serial.run(async () => {
      log.push('a start');
      await first.opened;
      log.push('a end');
    });
    const b = serial.run(async () => {
      log.push('b');
    });
    await Promise.resolve();
    expect(log).toEqual(['a start']);
    first.open();
    await Promise.all([a, b]);
    expect(log).toEqual(['a start', 'a end', 'b']);
  });

  it('runs the next call after a failure and still reports the failure to its caller', async () => {
    const serial = new Serial();
    const failed = serial.run(() => Promise.reject(new Error('boom')));
    const next = serial.run(async () => 'ok');
    await expect(failed).rejects.toThrow('boom');
    await expect(next).resolves.toBe('ok');
  });
});

describe('KeyedSerial', () => {
  it('serialises one key and lets other keys run meanwhile', async () => {
    const keyed = new KeyedSerial();
    const log: string[] = [];
    const hold = gate();
    const a1 = keyed.run('a', async () => {
      await hold.opened;
      log.push('a1');
    });
    const a2 = keyed.run('a', async () => {
      log.push('a2');
    });
    await keyed.run('b', async () => {
      log.push('b');
    });
    expect(log).toEqual(['b']);
    hold.open();
    await Promise.all([a1, a2]);
    expect(log).toEqual(['b', 'a1', 'a2']);
  });

  it('forgets a key once its queue is empty', async () => {
    const keyed = new KeyedSerial();
    await keyed.run('k', async () => 1);
    await Promise.resolve();
    expect((keyed as unknown as { tails: Map<string, unknown> }).tails.size).toBe(0);
  });
});
