import { describe, expect, it } from 'vitest';

import { coalesce } from '@/lib/coalesce';

describe('coalesce', () => {
  it('runs one at a time, once more for calls during a run', async () => {
    let runs = 0;
    let active = 0;
    let release: () => void = () => {};
    const run = coalesce(async () => {
      runs += 1;
      active += 1;
      expect(active).toBe(1);
      if (runs === 1) await new Promise<void>((resolve) => (release = resolve));
      active -= 1;
    });
    const first = run();
    const second = run();
    const third = run();
    expect(runs).toBe(1);
    release();
    await Promise.all([first, second, third]);
    expect(runs).toBe(2);
    await run();
    expect(runs).toBe(3);
  });

  it('starts afresh after a run fails', async () => {
    let calls = 0;
    const run = coalesce(async () => {
      calls += 1;
      if (calls === 1) throw new Error('boom');
    });
    await expect(run()).rejects.toThrow('boom');
    await run();
    expect(calls).toBe(2);
  });
});
