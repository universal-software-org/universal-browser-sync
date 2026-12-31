import { describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { SyncClient } from '@/api/client';
import { AccountManager } from '@/background/account';
import { JoinFlow, OfferFlow } from '@/background/pairing';
import { LoginKeys, PairingKeypair, generateSalt } from '@/crypto';
import { fromBase64, toBase64 } from '@/lib/bytes';
import { openDevices } from '@/lib/device-meta';
import { parsePairingLink } from '@/lib/pairing-link';
import { accountItem } from '@/lib/page-state';

import { DEFAULT_KDF, PASSPHRASE, serverUrl, signupDevice, uniqueLogin } from './helpers';

const creds = (login: string, passphrase = PASSPHRASE) => ({
  serverUrl: serverUrl(),
  login,
  passphrase,
  deviceName: 'Test browser',
});

const offerMeta = (login: string) => ({ login, name: 'Desktop', browser: 'firefox' as const });

/** An offer from `existing` and a new device that joined it. */
async function offerAndJoin(existing: Awaited<ReturnType<typeof signupDevice>>, name = 'New laptop') {
  const offer = await OfferFlow.start(existing.client, serverUrl(), offerMeta(existing.login));
  const join = await JoinFlow.join(serverUrl(), offer.code, { name, browser: 'chrome' });
  return { offer, join };
}

/** Runs the key exchange (commit, answer, reveal) and returns the number the new device shows. */
async function exchange(offer: OfferFlow, join: JoinFlow): Promise<string> {
  expect(await offer.poll()).toEqual({ state: 'waiting' });
  expect(await join.poll()).toEqual({ state: 'waiting' });
  await offer.poll();
  return join.sas!;
}

describe('device pairing through the real server', () => {
  it('hands the account key to the new device once its number is typed on the offering one', async () => {
    const existing = await signupDevice();
    const offer = await OfferFlow.start(existing.client, serverUrl(), offerMeta(existing.login));
    expect(await offer.poll()).toEqual({ state: 'waiting' });
    expect(offer.link).toBe(`${serverUrl()}/pair#${offer.code}`);

    // The link works as well as the code, in any case.
    const { serverUrl: linked, code } = parsePairingLink(offer.link);
    expect(linked).toBe(serverUrl());
    const join = await JoinFlow.join(linked!, code.toLowerCase(), { name: 'New laptop', browser: 'chrome' });
    expect(join.offer).toEqual(offerMeta(existing.login));
    expect(join.sas).toBeNull();

    const sas = await exchange(offer, join);
    expect(await offer.poll()).toEqual({ state: 'joined', device: { name: 'New laptop', browser: 'chrome' } });
    expect(await offer.confirm(`${sas.slice(0, 3)} ${sas.slice(3)}`, existing.key)).toEqual({
      state: 'added',
    });
    const done = await join.poll();
    if (done.state !== 'done') throw new Error(`expected done, got ${done.state}`);
    expect(done.accountKey.toBytes()).toEqual(existing.key.toBytes());
    expect(done.keys.login).toBe(existing.login);
    // The device authenticates with the token it made itself; the server only had its hash.
    const paired = new SyncClient(serverUrl(), done.session.device_token);
    expect((await paired.devices()).find((d) => d.current)).toBeDefined();
  });

  it('refuses plain http to a public host before contacting the server', async () => {
    const fetchSpy = vi.spyOn(globalThis, 'fetch');
    try {
      await expect(
        JoinFlow.join('http://sync.example.com', 'ABAAAAAAAAAAAAAAAA.AAAAAAAAAAAAAAAAAAAAAAAAAA', {
          name: 'Laptop',
          browser: 'chrome',
        }),
      ).rejects.toThrow(/https:\/\//);
      expect(fetchSpy).not.toHaveBeenCalled();
    } finally {
      fetchSpy.mockRestore();
    }
  });

  it('removes the device a browser set up again replaces', async () => {
    const existing = await signupDevice();
    const add = async (replaces?: string) => {
      const { offer, join } = await offerAndJoin(existing, 'Browser');
      const sas = await exchange(offer, join);
      await offer.poll();
      expect(await offer.confirm(sas, existing.key, replaces)).toEqual({ state: 'added' });
      const done = await join.poll();
      if (done.state !== 'done') throw new Error(`expected done, got ${done.state}`);
      return { id: done.session.device_id, client: new SyncClient(serverUrl(), done.session.device_token) };
    };
    const first = await add();
    // Set up again without saying so: a second device beside the first.
    const second = await add();
    expect(await existing.client.devices()).toHaveLength(3);
    // Replacing the first removes it and signs it out, and the count stays.
    const third = await add(first.id);
    const ids = (await existing.client.devices()).map((d) => d.id);
    expect(ids).toHaveLength(3);
    expect(ids).toContain(second.id);
    expect(ids).toContain(third.id);
    expect(ids).not.toContain(first.id);
    await expect(first.client.devices()).rejects.toMatchObject({ status: 401 });
    // Only another device of the account can be replaced.
    const { offer, join } = await offerAndJoin(existing, 'Browser');
    const sas = await exchange(offer, join);
    await offer.poll();
    await expect(offer.confirm(sas, existing.key, existing.deviceId)).rejects.toMatchObject({ status: 400 });
  });

  it('cancels after three wrong numbers', async () => {
    const existing = await signupDevice();
    const { offer, join } = await offerAndJoin(existing);
    const sas = await exchange(offer, join);
    const wrong = String((Number(sas) + 1) % 1_000_000).padStart(6, '0');
    expect(await offer.confirm(wrong, existing.key)).toEqual({ state: 'wrong', left: 2 });
    expect(await offer.confirm(wrong, existing.key)).toEqual({ state: 'wrong', left: 1 });
    expect(await offer.confirm(wrong, existing.key)).toEqual({ state: 'cancelled' });
    // Even the right number is too late now, and the new device hears the offer is gone.
    expect(await offer.confirm(sas, existing.key)).toEqual({ state: 'cancelled' });
    await expect(join.poll()).rejects.toMatchObject({ status: 404 });
    expect(await offer.poll()).toEqual({ state: 'gone' });
  });

  it('refuses a number when a relay swapped the keys on the way', async () => {
    const existing = await signupDevice();
    const { offer, join } = await offerAndJoin(existing);
    // The relay answers the new device's poll with a key of its own instead of the offering device's.
    const real = globalThis.fetch;
    const ownKeypair = PairingKeypair.generate();
    const own = ownKeypair.publicKey();
    ownKeypair.free();
    const relay = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const response = await real(input, init);
      if (!new URL(input instanceof Request ? input.url : String(input)).pathname.endsWith('/result')) return response;
      const body = (await response.json()) as { existing_public_key?: string | null };
      if (body.existing_public_key) body.existing_public_key = toBase64(own);
      return Response.json(body);
    });
    try {
      const sas = await exchange(offer, join);
      expect(await offer.confirm(sas, existing.key)).toEqual({ state: 'wrong', left: 2 });
    } finally {
      relay.mockRestore();
    }
    // Nothing was handed over.
    expect(await join.poll()).toMatchObject({ state: 'waiting' });
  });

  it('rejects malformed codes and a second joiner', async () => {
    const existing = await signupDevice();
    const device = { name: 'n', browser: 'firefox' as const };
    await expect(JoinFlow.join(serverUrl(), 'not a code', device)).rejects.toThrow(/not a valid pairing code/);
    const { offer } = await offerAndJoin(existing);
    await expect(JoinFlow.join(serverUrl(), offer.code, device)).rejects.toThrow(/Another device already used/);
    // A code for a channel that isn't there.
    const other = await OfferFlow.start(existing.client, serverUrl(), offerMeta(existing.login));
    await other.cancel();
    await expect(JoinFlow.join(serverUrl(), other.code, device)).rejects.toThrow(/expired or is wrong/);
  });

  it('parses pairing links', () => {
    expect(parsePairingLink(' https://sync.example.com/pair#ABC.DEF ')).toEqual({
      serverUrl: 'https://sync.example.com',
      code: 'ABC.DEF',
    });
    expect(parsePairingLink('http://tower:8080/sync/pair#A.B')).toEqual({
      serverUrl: 'http://tower:8080/sync',
      code: 'A.B',
    });
    expect(parsePairingLink('ABC.DEF')).toEqual({ serverUrl: null, code: 'ABC.DEF' });
    expect(() => parsePairingLink('https://evil.example.com/login#ABC.DEF')).toThrow(/not a pairing link/);
    expect(() => parsePairingLink('javascript:alert(1)/pair#A.B')).toThrow(/not a pairing link/);
  });

  it('signs the new device in through the account manager', async () => {
    const existing = await signupDevice(uniqueLogin(), DEFAULT_KDF);
    const { offer, join } = await offerAndJoin(existing, 'n');
    const sas = await exchange(offer, join);
    await offer.confirm(sas, existing.key);
    const done = await join.poll();
    if (done.state !== 'done') throw new Error('expected done');

    const account = new AccountManager('firefox');
    await account.adoptPairedSession(serverUrl(), 'n', done.session, done.keys, done.accountKey);
    expect(await account.status()).toMatchObject({ state: 'unlocked', login: existing.login });
    // The paired device named itself once it held the account key.
    const { key, client } = await account.requireUnlocked();
    expect(openDevices(key, await client.devices()).find((d) => d.current)).toMatchObject({
      name: 'n',
      browser: 'firefox',
    });
    // Offline unlock then uses the account passphrase, which the pairing never needed.
    await account.lock();
    await account.unlock(PASSPHRASE);
    expect((await account.accountKey())!.toBytes()).toEqual(existing.key.toBytes());
  });
});

describe('recovery and passphrase changes', () => {
  it('recovers with the recovery key and sets a new passphrase', async () => {
    const login = uniqueLogin();
    const first = new AccountManager('firefox');
    const recoveryKey = await first.signup(creds(login));
    const originalKey = (await first.accountKey())!.toBytes();

    fakeBrowser.reset(); // a new browser, passphrase forgotten
    const recovered = new AccountManager('chrome');
    await expect(
      recovered.recover({ ...creds(login, 'new passphrase 123'), recoveryKey: 'AAAA-BBBB' }),
    ).rejects.toThrow(/Check it for typos/);
    // One character off fails the checksum, before anything reaches the server.
    const typo = (recoveryKey[0] === 'A' ? 'B' : 'A') + recoveryKey.slice(1);
    await expect(recovered.recover({ ...creds(login, 'new passphrase 123'), recoveryKey: typo })).rejects.toThrow(
      /Check it for typos/,
    );
    await recovered.recover({ ...creds(login, 'new passphrase 123'), recoveryKey: recoveryKey.toLowerCase() });
    expect((await recovered.accountKey())!.toBytes()).toEqual(originalKey);

    fakeBrowser.reset();
    await expect(new AccountManager('chrome').login(creds(login))).rejects.toThrow('Wrong login or passphrase');
    await new AccountManager('chrome').login(creds(login, 'new passphrase 123'));
  });

  it('changes the passphrase, and other devices follow for offline unlock', async () => {
    const login = uniqueLogin();
    const account = new AccountManager('firefox');
    await account.signup(creds(login));
    await expect(account.changePassphrase('wrong', 'another passphrase')).rejects.toThrow(
      'Current passphrase is wrong',
    );
    await account.changePassphrase(PASSPHRASE, 'another passphrase');
    await account.lock();
    await expect(account.unlock(PASSPHRASE)).rejects.toThrow('Wrong passphrase');
    await account.unlock('another passphrase');

    // Another device changes the passphrase through the API; this device's
    // local key material is now stale until it refreshes.
    const client = new SyncClient(serverUrl(), (await accountItem.getValue())!.deviceToken);
    const current = (await client.state()).identity!.account;
    const currentKeys = LoginKeys.derive(
      'another passphrase',
      fromBase64(current.salt),
      current.kdf.alg,
      current.kdf.m_cost,
      current.kdf.t_cost,
      current.kdf.p_cost,
    );
    const salt = generateSalt();
    const { alg, m_cost, t_cost, p_cost } = DEFAULT_KDF;
    const nextKeys = LoginKeys.derive('third passphrase!', salt, alg, m_cost, t_cost, p_cost);
    await client.changePassphrase(toBase64(currentKeys.authKey()), {
      salt: toBase64(salt),
      kdf: DEFAULT_KDF,
      auth_key: toBase64(nextKeys.authKey()),
      wrapped_ak: toBase64(nextKeys.wrapAccountKey((await account.accountKey())!)),
    });
    await account.lock();
    await expect(account.unlock('third passphrase!')).rejects.toThrow('Wrong passphrase');

    await account.refreshKeys((await client.state()).identity!.account);
    await account.unlock('third passphrase!');
  });
});
