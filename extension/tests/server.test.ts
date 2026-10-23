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

describe('probeServer version handshake', () => {
  /** Answers /healthz with ok and /v1/info with `info` (a status, or a JSON body). */
  const serverWith = (info: number | object) =>
    (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith('/healthz')) return { status: 200, ok: true, type: 'basic', text: async () => 'ok' } as Response;
      return typeof info === 'number'
        ? ({ status: info, ok: false, type: 'basic', text: async () => '' } as Response)
        : ({ status: 200, ok: true, type: 'basic', text: async () => JSON.stringify(info) } as Response);
    }) as typeof fetch;

  it('accepts a server speaking the same API, or one that predates /v1/info', async () => {
    expect((await probeServer('https://x', serverWith({ api: 1, server: '0.1.0', min_client: '0.1.0' }))).state).toBe(
      'ok',
    );
    expect((await probeServer('https://x', serverWith(404))).state).toBe('ok');
    expect((await probeServer('https://x', serverWith({ nonsense: true }))).state).toBe('ok');
  });

  it('says which side to update', async () => {
    expect((await probeServer('https://x', serverWith({ api: 2 }))).message).toContain('Update the extension');
    expect((await probeServer('https://x', serverWith({ api: 0 }))).message).toContain('Update the server');
  });

  it('reports how sign-up works, when the server says', async () => {
    for (const registration of ['open', 'invite', 'closed']) {
      expect(await probeServer('https://x', serverWith({ api: 1, registration }))).toMatchObject({
        state: 'ok',
        registration,
      });
    }
    expect(
      (await probeServer('https://x', serverWith({ api: 1, registration: 'maybe' }))).registration,
    ).toBeUndefined();
    expect((await probeServer('https://x', serverWith(404))).registration).toBeUndefined();
    // The real dev server is open.
    expect((await probeServer(serverUrl())).registration).toBe('open');
  });
});
