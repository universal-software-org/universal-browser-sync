import { describe, expect, it } from 'vitest';

import { fileLimit, formatSize } from '@/ui/size';

const MiB = 1024 * 1024;

describe('sizes', () => {
  it('reads in KiB, MiB or GiB', () => {
    expect(formatSize(1)).toBe('1 KiB');
    expect(formatSize(25 * MiB)).toBe('25 MiB');
    expect(formatSize(1024 * MiB)).toBe('1 GiB');
    expect(formatSize(1536 * MiB)).toBe('1.5 GiB');
  });

  it('limits a file to the storage left when that is less than the per-file limit', () => {
    expect(fileLimit(1024 * MiB)).toEqual({ bytes: 1024 * MiB, byStorage: false });
    expect(fileLimit(1024 * MiB, { usedBytes: 0, quotaBytes: 2048 * MiB })).toEqual({
      bytes: 1024 * MiB,
      byStorage: false,
    });
    expect(fileLimit(1024 * MiB, { usedBytes: 180 * MiB, quotaBytes: 500 * MiB })).toEqual({
      bytes: 320 * MiB,
      byStorage: true,
    });
    expect(fileLimit(25 * MiB, { usedBytes: 600 * MiB, quotaBytes: 500 * MiB })).toEqual({ bytes: 0, byStorage: true });
  });
});
