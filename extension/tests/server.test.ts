import { describe, expect, it } from 'vitest';

import { probeServer } from '@/background/server';

import { serverUrl } from './helpers';

const reply = (status: number, body = '', extra: Partial<Response> = {}) =>
  (async () =>
    ({
      status,
      ok: status >= 200 && status < 300,
      type: 'basic',
      text: async () => body,
      ...extra,
    }) as Response) as typeof fetch;

describe('probeServer', () => {
  it('reports a running sync server as reachable', async () => {
    expect((await probeServer(serverUrl())).state).toBe('ok');
  });

  it('tells the failure kinds apart', async () => {
    expect(await probeServer('http://127.0.0.1:1')).toMatchObject({
      state: 'error',
      message: 'Cannot reach the server.',
    });
    expect((await probeServer('https://x', reply(403))).message).toContain('HTTP 403');
    expect((await probeServer('https://x', reply(0, '', { type: 'opaqueredirect', ok: false }))).message).toContain(
      'sign-in page',
    );
    expect((await probeServer('https://x', reply(200, '<html>'))).message).toContain('not a sync server');
    expect((await probeServer('https://x', reply(502))).message).toContain('HTTP 502');
  });
});
