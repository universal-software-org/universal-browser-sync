// Device pairing, both sides. Mirrors `ubs_client::{OfferedPairing, JoinedPairing}`; the crypto
// (hybrid X25519 + ML-KEM-768 + code secret, short code, sealing) lives in ubs-crypto.
//
// The signed-in device offers: it shows a code (and a QR of its link). The new device joins with
// it, confirms the account, and shows a six-digit number that the user types on the offering
// device, which then seals the account key to it.
import { ApiError, type AccountKeys, type SessionResponse, SyncClient } from '@/api/client';
import { AccountKey, PairingChannel, PairingCode, PairingKeypair, initCrypto } from '@/crypto';
import { fromBase64, sha256, toBase64, toBase64Url } from '@/lib/bytes';
import { channelCell, joinToken } from '@/lib/cell';
import { type DeviceMetaData, UNNAMED_DEVICE } from '@/lib/device-meta';
import type { Handlers } from '@/lib/messages';
import { pairingLink } from '@/lib/pairing-link';
import { type OfferMetaData, openOfferMeta, openPairingMeta, sealPairingMeta } from '@/lib/pairing-meta';
import { normalizeServerUrl } from '@/lib/server-url';

import type { AccountManager, BrowserName } from './account';
import { wipeLocalData } from './wipe';

/** Wrong numbers allowed before the offer is withdrawn. */
export const SAS_TRIES = 3;

export type OfferProgress =
  | { state: 'waiting' }
  | { state: 'joined'; device: DeviceMetaData | null }
  /** Expired, or withdrawn. */
  | { state: 'gone' };

export type ConfirmResult = { state: 'added' } | { state: 'wrong'; left: number } | { state: 'cancelled' };

/** The signed-in device: offers the account to whoever enters its code, then checks their number. */
export class OfferFlow {
  private keypair: PairingKeypair | undefined;
  private channel: PairingChannel | undefined;
  /** What the joiner committed to, as first seen. */
  private committed: string | undefined;
  private answered = false;
  private triesLeft = SAS_TRIES;
  private withdrawn = false;
  /** What the joining device says it is called; null until it joins or if unreadable. */
  device: DeviceMetaData | null = null;

  private constructor(
    private readonly client: SyncClient,
    private readonly serverUrl: string,
    private readonly pairingCode: PairingCode,
    keypair: PairingKeypair,
    /** When the server drops the offer, in ms since the epoch. */
    readonly expires: number,
  ) {
    this.keypair = keypair;
  }

  static async start(client: SyncClient, serverUrl: string, meta: OfferMetaData): Promise<OfferFlow> {
    await initCrypto();
    const keypair = PairingKeypair.generate();
    // The secret comes first: the join token and our details need only it, the channel ID comes back.
    const code = PairingCode.generate();
    try {
      const joinHash = await sha256(code.joinToken());
      const offered = await client.pairingOffer({
        meta: sealPairingMeta(code, false, meta),
        join_hash: toBase64(joinHash),
      });
      code.assign(offered.channel_id);
      return new OfferFlow(client, serverUrl, code, keypair, offered.expires);
    } catch (err) {
      keypair.free();
      code.free();
      throw err;
    }
  }

  /** What the user types on the new device. */
  get code(): string {
    return this.pairingCode.toString();
  }

  /** What the QR code holds. */
  get link(): string {
    return pairingLink(this.serverUrl, this.code);
  }

  async poll(): Promise<OfferProgress> {
    if (this.withdrawn) return { state: 'gone' };
    if (this.channel) return { state: 'joined', device: this.device };
    let status;
    try {
      status = await this.client.pairingStatus(this.pairingCode.channelId());
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) return { state: 'gone' };
      throw err;
    }
    if (!status.new_public_key_hash) return { state: 'waiting' };
    // Our key goes out only once the joiner's is fixed, and that one must stay the one first seen:
    // otherwise a relay could pick each key after seeing the other.
    this.committed ??= status.new_public_key_hash;
    if (this.committed !== status.new_public_key_hash) throw new Error('The pairing commitment changed');
    if (!this.answered) {
      await this.client.pairingRespond(this.pairingCode.channelId(), toBase64(this.keypair!.publicKey()));
      this.answered = true;
    }
    if (!status.new_public_key) return { state: 'waiting' };
    const peer = fromBase64(status.new_public_key);
    if (toBase64(await sha256(peer)) !== this.committed) {
      throw new Error('The pairing key does not match its commitment');
    }
    const keypair = this.keypair!;
    this.keypair = undefined;
    // finish() consumes the keypair.
    this.channel = keypair.finish(false, this.pairingCode, peer);
    this.device = openPairingMeta(this.pairingCode, status.new_meta);
    return { state: 'joined', device: this.device };
  }

  /**
   * Approves the joined device if `typed` is the number it shows. After {@link SAS_TRIES} wrong
   * numbers the offer is withdrawn: someone may be guessing. `replaces` is a device of the account
   * to remove as the new one is added: the same browser, set up again.
   */
  async confirm(typed: string, accountKey: AccountKey, replaces?: string): Promise<ConfirmResult> {
    if (!this.channel) throw new Error('No device has joined yet');
    if (this.withdrawn || this.triesLeft <= 0) return { state: 'cancelled' };
    if (typed.replace(/\s/g, '') !== this.channel.sas()) {
      this.triesLeft -= 1;
      if (this.triesLeft > 0) return { state: 'wrong', left: this.triesLeft };
      await this.cancel();
      return { state: 'cancelled' };
    }
    await this.client.pairingComplete(
      this.pairingCode.channelId(),
      toBase64(this.channel.seal(accountKey.toBytes())),
      replaces,
    );
    return { state: 'added' };
  }

  /** Withdraws the offer. Already gone counts as done. */
  async cancel(): Promise<void> {
    this.withdrawn = true;
    await this.client.pairingCancel(this.pairingCode.channelId()).catch((err: unknown) => {
      if (!(err instanceof ApiError && err.status === 404)) throw err;
    });
  }

  dispose(): void {
    this.keypair?.free();
    this.channel?.free();
    this.pairingCode.free();
  }
}

export type JoinProgress =
  | { state: 'waiting' }
  | { state: 'done'; session: SessionResponse; keys: AccountKeys; accountKey: AccountKey };

/** The device being added: joins an offer, shows its number, then receives the account key. */
export class JoinFlow {
  private channel: PairingChannel | undefined;

  private constructor(
    private readonly client: SyncClient,
    private readonly pairingCode: PairingCode,
    /** Held until the offering device's key arrives; then revealed and used up. */
    private keypair: PairingKeypair | undefined,
    /** The device token this device made for itself; the server only ever sees its hash. */
    private readonly token: string,
    /** The account and device that offered, as they describe themselves. */
    readonly offer: OfferMetaData,
  ) {}

  static async join(serverUrl: string, code: string, device: DeviceMetaData): Promise<JoinFlow> {
    const normalizedServer = normalizeServerUrl(serverUrl);
    await initCrypto();
    let pairingCode: PairingCode;
    try {
      pairingCode = PairingCode.parse(code.trim());
    } catch {
      throw new Error('That is not a valid pairing code');
    }
    const keypair = PairingKeypair.generate();
    try {
      const client = new SyncClient(normalizedServer);
      // Same shape as the tokens the server makes: the cell that opened the channel, then 32 random
      // bytes in base64url. Only the secret after the cell is hashed.
      const cell = channelCell(pairingCode.channelId());
      if (!cell) throw new Error('That is not a valid pairing code');
      const secret = toBase64Url(crypto.getRandomValues(new Uint8Array(32)));
      const token = joinToken(cell, secret);
      const joined = await client
        .pairingJoin(pairingCode.channelId(), pairingCode.joinToken(), {
          public_key_hash: toBase64(await sha256(keypair.publicKey())),
          token_hash: toBase64(await sha256(secret)),
          meta: sealPairingMeta(pairingCode, true, device),
        })
        .catch((err: unknown) => {
          if (err instanceof ApiError && err.status === 404) throw new Error('This code has expired or is wrong');
          if (err instanceof ApiError && err.code === 'already_joined')
            throw new Error('Another device already used this code');
          throw err;
        });
      // Only the holder of the code could have sealed this, so it also proves the offer is genuine.
      const offer = openOfferMeta(pairingCode, joined.existing_meta);
      if (!offer) throw new Error('This code does not match the offer on the server');
      return new JoinFlow(client, pairingCode, keypair, token, offer);
    } catch (err) {
      keypair.free();
      pairingCode.free();
      throw err;
    }
  }

  /** The number to type on the offering device; null until {@link poll} has exchanged keys. */
  get sas(): string | null {
    return this.channel?.sas() ?? null;
  }

  /**
   * The first polls exchange keys: the offering device's arrives only after it has seen this
   * device's commitment, and this device reveals its own only after that. Throws (404) once the
   * offer is withdrawn or expired.
   */
  async poll(): Promise<JoinProgress> {
    const result = await this.client.pairingResult(this.pairingCode.channelId(), this.token);
    if (!this.channel) {
      if (!result.existing_public_key || !this.keypair) return { state: 'waiting' };
      const keypair = this.keypair;
      await this.client.pairingReveal(this.pairingCode.channelId(), this.token, toBase64(keypair.publicKey()));
      this.keypair = undefined;
      // finish() consumes the keypair.
      this.channel = keypair.finish(true, this.pairingCode, fromBase64(result.existing_public_key));
    }
    if (!result.sealed || !result.session || !result.keys) return { state: 'waiting' };
    const accountKey = AccountKey.fromBytes(this.channel.open(fromBase64(result.sealed)));
    const session: SessionResponse = { ...result.session, device_token: this.token };
    return { state: 'done', session, keys: result.keys, accountKey };
  }

  dispose(): void {
    this.keypair?.free();
    this.channel?.free();
    this.pairingCode.free();
  }
}

export type PairingHandlers = Pick<
  Handlers,
  'offerStart' | 'offerPoll' | 'offerConfirm' | 'offerCancel' | 'joinStart' | 'joinAccept' | 'joinPoll' | 'joinCancel'
>;

/** Holds the active offer or join flow for the background controller's message handlers. */
export class PairingSession {
  private offer: OfferFlow | undefined;
  private joining:
    | { flow: JoinFlow; serverUrl: string; deviceName: string; replaceLocal: boolean; accepted: boolean }
    | undefined;

  constructor(
    private readonly account: AccountManager,
    private readonly browserName: BrowserName,
    private readonly refreshDevices: () => Promise<void>,
    private readonly onUnlocked: () => Promise<void>,
  ) {}

  endOffer(): void {
    this.offer?.dispose();
    this.offer = undefined;
  }

  private endJoin(): void {
    this.joining?.flow.dispose();
    this.joining = undefined;
  }

  handlers(): PairingHandlers {
    return {
      offerStart: async () => {
        const { account, client } = await this.account.requireUnlocked();
        this.endOffer();
        const meta = { login: account.login, name: account.deviceName, browser: this.browserName };
        this.offer = await OfferFlow.start(client, account.serverUrl, meta);
        return { code: this.offer.code, link: this.offer.link, expires: this.offer.expires };
      },
      offerPoll: async () => {
        if (!this.offer) return { state: 'none' };
        const progress = await this.offer.poll();
        if (progress.state === 'gone') this.endOffer();
        if (progress.state !== 'joined') return { state: progress.state };
        return { state: 'joined', deviceName: progress.device?.name ?? UNNAMED_DEVICE };
      },
      offerConfirm: async ({ sas, replaces }) => {
        const offer = this.offer;
        if (!offer) return { state: 'cancelled' };
        const { key } = await this.account.requireUnlocked();
        const result = await offer.confirm(sas, key, replaces);
        if (result.state === 'wrong') return result;
        this.endOffer();
        if (result.state === 'cancelled') return result;
        void this.refreshDevices();
        return { state: 'added', deviceName: offer.device?.name ?? UNNAMED_DEVICE };
      },
      offerCancel: async () => {
        const offer = this.offer;
        this.endOffer();
        await offer?.cancel();
        return {};
      },
      joinStart: async ({ serverUrl, code, deviceName, replaceLocal }) => {
        this.endJoin();
        const flow = await JoinFlow.join(serverUrl, code, { name: deviceName, browser: this.browserName });
        this.joining = { flow, serverUrl, deviceName, replaceLocal: replaceLocal === true, accepted: false };
        return { login: flow.offer.login, deviceName: flow.offer.name };
      },
      joinAccept: async () => {
        if (!this.joining) throw new Error('No pairing in progress');
        this.joining.accepted = true;
        return {};
      },
      joinPoll: async () => {
        const pending = this.joining;
        if (!pending?.accepted) return { state: 'none' };
        let progress;
        try {
          progress = await pending.flow.poll();
        } catch (err) {
          if (!(err instanceof ApiError && err.status === 404)) throw err;
          this.endJoin();
          return { state: 'gone' };
        }
        if (progress.state !== 'done') {
          const sas = pending.flow.sas;
          return sas ? { state: progress.state, sas } : progress;
        }
        this.endJoin();
        await this.account.adoptPairedSession(
          pending.serverUrl,
          pending.deviceName,
          progress.session,
          progress.keys,
          progress.accountKey,
        );
        if (pending.replaceLocal) await wipeLocalData();
        await this.onUnlocked();
        return { state: 'done' };
      },
      joinCancel: async () => {
        this.endJoin();
        return {};
      },
    };
  }
}
