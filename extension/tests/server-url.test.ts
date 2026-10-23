import { describe, expect, it } from 'vitest';

import { isInsecureServer, isPrivateHost } from '../src/lib/server-url';

describe('isPrivateHost', () => {
  it.each([
    'localhost',
    '127.0.0.1',
    '[::1]',
    '10.0.0.5',
    '172.16.0.1',
    '172.31.255.1',
    '192.168.1.20',
    '169.254.1.1',
    '[fd12:3456::1]',
    '[fe80::1]',
    'tower',
    'nas.local',
  ])('allows %s', (host) => expect(isPrivateHost(host)).toBe(true));

  it.each([
    'example.com',
    '8.8.8.8',
    '172.32.0.1',
    '172.15.0.1',
    '192.169.1.1',
    '11.0.0.1',
    '[2001:db8::1]',
    'a.b.com',
    'box.lan',
    'x.home.arpa',
    'x.internal',
  ])('refuses %s', (host) => expect(isPrivateHost(host)).toBe(false));
});

describe('isInsecureServer', () => {
  it('flags http except on this machine', () => {
    expect(isInsecureServer('http://192.168.1.20:8787')).toBe(true);
    expect(isInsecureServer('http://tower:8787')).toBe(true);
    expect(isInsecureServer('http://localhost:8080')).toBe(false);
    expect(isInsecureServer('https://192.168.1.20')).toBe(false);
    expect(isInsecureServer('not a url')).toBe(false);
  });
});
