import { beforeEach, describe, expect, it } from 'vitest';

import { knownServers, knownServersItem, rememberServer } from '@/lib/known-servers';

describe('known servers', () => {
  beforeEach(async () => {
    await knownServersItem.setValue([]);
  });

  it('lists the most recently used server first, without duplicates', async () => {
    await rememberServer('https://a.example');
    await rememberServer('https://b.example');
    await rememberServer('https://a.example');
    expect(await knownServers()).toEqual(['https://a.example', 'https://b.example']);
  });

  it('keeps a bounded list', async () => {
    for (let i = 0; i < 20; i++) await rememberServer(`https://s${i}.example`);
    const servers = await knownServers();
    expect(servers).toHaveLength(8);
    expect(servers[0]).toBe('https://s19.example');
  });
});
