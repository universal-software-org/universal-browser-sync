import { describe, expect, it } from 'vitest';

import { ApiError, ResponseTooLargeError, isNetworkError, readCapped, withTimeout } from '@/api/client';

describe('withTimeout', () => {
  it('abandons a request that gets no answer', async () => {
    // A fetch that never answers, but honours abort like the real one.
    const hanging = ((_: unknown, init?: RequestInit) =>
      new Promise((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => reject(init.signal!.reason));
      })) as typeof fetch;
    const err = await withTimeout(hanging, 30)('https://example.test/').catch((e: unknown) => e);
    expect(isNetworkError(err)).toBe(true);
  });

  it("still honours the caller's own abort", async () => {
    const hanging = ((_: unknown, init?: RequestInit) =>
      new Promise((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => reject(init.signal!.reason));
      })) as typeof fetch;
    const own = new AbortController();
    const pending = withTimeout(hanging, 60_000)('https://example.test/', { signal: own.signal }).catch(
      (e: unknown) => e,
    );
    own.abort();
    expect(isNetworkError(await pending)).toBe(true);
  });

  it('passes answers through', async () => {
    const ok = (() => Promise.resolve(new Response('hi'))) as typeof fetch;
    expect(await (await withTimeout(ok, 1000)('https://example.test/')).text()).toBe('hi');
  });
});

describe('isNetworkError', () => {
  it("recognises each browser's offline failure, with or without the collection prefix", () => {
    for (const message of [
      'Failed to fetch',
      'NetworkError when attempting to fetch resource.',
      'Load failed',
      'tabs: Failed to fetch',
    ]) {
      expect(isNetworkError(new TypeError(message)), message).toBe(true);
    }
  });

  it('does not mistake real failures for being offline', () => {
    expect(isNetworkError(new ApiError(500, 'internal', 'boom'))).toBe(false);
    expect(isNetworkError(new ApiError(401, 'unauthorized', ''))).toBe(false);
    expect(isNetworkError(new TypeError("Cannot read properties of undefined (reading 'x')"))).toBe(false);
    expect(isNetworkError(new Error('Failed to fetch'))).toBe(false);
  });
});

describe('readCapped', () => {
  it('reads a body within the cap', async () => {
    expect(await readCapped(new Response(new Uint8Array([1, 2, 3])), 3)).toEqual(new Uint8Array([1, 2, 3]));
  });

  it('refuses a body that declares itself too large without reading it', async () => {
    let pulled = false;
    const body = new ReadableStream<Uint8Array>({
      pull() {
        pulled = true;
      },
    });
    const resp = new Response(body, { headers: { 'Content-Length': '1000' } });
    await expect(readCapped(resp, 999)).rejects.toBeInstanceOf(ResponseTooLargeError);
    expect(pulled).toBe(false);
  });

  it('stops reading an endless body once it passes the cap', async () => {
    let sent = 0;
    const endless = new ReadableStream<Uint8Array>({
      pull(controller) {
        sent += 1024;
        controller.enqueue(new Uint8Array(1024));
      },
    });
    await expect(readCapped(new Response(endless), 10 * 1024)).rejects.toBeInstanceOf(ResponseTooLargeError);
    expect(sent).toBeLessThan(16 * 1024);
  });
});
