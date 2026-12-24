import { describe, expect, it, vi } from 'vitest';

import { SyncClient, isMoved, isMoving, pushUrl } from '@/api/client';
import { AccountManager } from '@/background/account';
import { PushChannel } from '@/background/push';
import { Syncer } from '@/background/sync';
import { joinToken, splitToken } from '@/lib/cell';
import { collectionSettingsItem } from '@/lib/storage';
import { accountItem } from '@/lib/page-state';

import { PASSPHRASE, addDevice, freeze, moveAccount, serverUrl, signupDevice, uniqueLogin } from './helpers';

const record = { id: 'x', schema: 1, deleted: false, payload: new Uint8Array([1]), ttl_secs: null };

function inCell(token: string, cell: string): string {
  return joinToken(cell, splitToken(token)!.secret);
}

describe('accounts that move to another cell', () => {
  it('wait while the account is copied, then follow it with the same secret', async () => {
    const a = await signupDevice();
    await a.client.uploadRecords('tabs', [record]);
    const before = await a.client.getRecords('tabs', {});

    await freeze(a.login);
    const write = await a.client.uploadRecords('tabs', [record], before.last_modified).catch((e: unknown) => e);
    expect(isMoving(write)).toBe(true);
    expect((await a.client.getRecords('tabs', {})).records).toHaveLength(1);
    await freeze(a.login, false);

    const moved = vi.fn();
    const client = new SyncClient(serverUrl(), a.client.token, undefined, moved);
    await moveAccount(a.login, 'c9', async () => {
      const err = await client.devices().catch((e: unknown) => e);
      expect(isMoved(err)).toBe(true);
      expect(err).toMatchObject({ status: 421, cell: 'c9' });
    });
    expect(moved).toHaveBeenCalledWith('c9');

    const after = await new SyncClient(serverUrl(), inCell(a.client.token!, 'c9')).getRecords('tabs', {});
    expect(after.records).toHaveLength(1);
    // Same epoch: nothing to upload again.
    expect(after.epoch).toBe(before.epoch);
  });

  it('are followed by the push channel, which names its cell', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    expect(pushUrl(serverUrl(), b.client.token)).toMatch(/\/v1\/ws\?cell=c7$/);
    const events: string[] = [];
    const push = new PushChannel(b.client.pushUrl(), b.client.token!, {
      onReady: () => events.push('ready'),
      onChanged: () => undefined,
      onRecords: () => undefined,
      onCommand: () => undefined,
      onFailed: () => undefined,
      onRevoked: () => events.push('revoked'),
      onMoved: (cell) => events.push(`moved:${cell}`),
    });
    push.start();
    try {
      await vi.waitFor(() => expect(events).toContain('ready'));
      await moveAccount(a.login, 'c9', () => vi.waitFor(() => expect(events).toContain('moved:c9')));
      expect(events).not.toContain('revoked');
      expect(push.connected).toBe(false);
    } finally {
      push.stop();
    }
  });

  it('update the signed-in token once, keeping the device signed in', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    const onMoved = vi.fn(async () => undefined);
    account.onMoved = onMoved;
    await account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Test browser' });
    await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
    const token = (await accountItem.getValue())!.deviceToken;
    expect(splitToken(token)?.cell).toBe('c7');

    const syncer = new Syncer(account, 'firefox');
    await moveAccount(login, 'c9', async () => {
      // A sync meets the old cell's 421 and switches to the new cell, quietly.
      expect((await syncer.syncAll()).error).toBeUndefined();
      expect((await accountItem.getValue())!.deviceToken).toBe(inCell(token, 'c9'));
      expect(onMoved).toHaveBeenCalledTimes(1);
      // Others that saw the 421 too change nothing more.
      await account.moved(token, 'c9');
      expect(onMoved).toHaveBeenCalledTimes(1);
    });

    expect((await syncer.syncAll()).error).toBeUndefined();
    expect((await account.status()).state).toBe('unlocked');
  });
});
