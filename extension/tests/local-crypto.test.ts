import { describe, expect, it } from 'vitest';

import { openLocal, sealLocal } from '../src/lib/local-crypto';

const newKey = () => crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);

describe('local-crypto', () => {
  it('opens what it sealed, under the same label', async () => {
    const key = await newKey();
    const sealed = await sealLocal(key, 'a', new Uint8Array([1, 2, 3]));
    expect(sealed[0]).toBe(1);
    expect([...(await openLocal(key, 'a', sealed))]).toEqual([1, 2, 3]);
  });

  it('does not open under another label, key or version', async () => {
    const key = await newKey();
    const sealed = await sealLocal(key, 'a', new Uint8Array([9]));
    await expect(openLocal(key, 'b', sealed)).rejects.toThrow();
    await expect(openLocal(await newKey(), 'a', sealed)).rejects.toThrow();
    const other = sealed.slice();
    other[0] = 2;
    await expect(openLocal(key, 'a', other)).rejects.toThrow();
  });

  it('seals the same bytes differently each time', async () => {
    const key = await newKey();
    const a = await sealLocal(key, 'a', new Uint8Array([1]));
    const b = await sealLocal(key, 'a', new Uint8Array([1]));
    expect(a).not.toEqual(b);
  });
});
