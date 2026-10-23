import { afterEach, describe, expect, it, vi } from 'vitest';
import { browser } from 'wxt/browser';

import { SUPPORTED_API, SyncClient, clientHeader } from '@/api/client';
import { compareVersions, parseVersion } from '@/lib/version';

import { serverUrl } from './helpers';

describe('versions', () => {
  it('parses major.minor.patch and ignores suffixes', () => {
    expect(parseVersion('0.1.0')).toEqual([0, 1, 0]);
    expect(parseVersion('1.22.3-beta.1')).toEqual([1, 22, 3]);
    for (const bad of ['', '1', '1.2', 'v1.2.3', '1.2.x']) expect(parseVersion(bad), bad).toBeNull();
  });

  it('compares numerically', () => {
    expect(compareVersions([0, 10, 0], [0, 9, 0])).toBeGreaterThan(0);
    expect(compareVersions([0, 9, 0], [0, 10, 0])).toBeLessThan(0);
    expect(compareVersions([1, 2, 3], [1, 2, 3])).toBe(0);
  });
});

describe('client header', () => {
  const withManifestVersion = (version: string) =>
    vi
      .spyOn(browser.runtime, 'getManifest')
      .mockReturnValue({ version } as ReturnType<typeof browser.runtime.getManifest>);
  afterEach(() => vi.restoreAllMocks());

  it('names the extension and its version', () => {
    withManifestVersion('1.2.3');
    expect(clientHeader()).toBe('extension/1.2.3');
  });

  it('is left out when the version is unreadable', () => {
    withManifestVersion('dev');
    expect(clientHeader()).toBeNull();
  });

  it('lets the real server turn away a client that is too old, and accept a current one', async () => {
    withManifestVersion('0.0.1');
    const old = await new SyncClient(serverUrl()).info().catch((e: unknown) => e);
    expect(old).toMatchObject({ status: 426, code: 'client_too_old' });

    withManifestVersion('0.1.0');
    expect(await new SyncClient(serverUrl()).info()).toMatchObject({ api: SUPPORTED_API });
  });
});
