// Device pairing, both sides. Mirrors `ubs_client::{NewDevicePairing,
// PairingApproval}`; the crypto (X25519 + code secret, short code, sealing)
// lives in ubs-crypto.
import { type AccountKeys, type NewDevice, type SessionResponse, SyncClient } from '@/api/client';
import { AccountKey, PairingChannel, PairingCode, PairingKeypair, initCrypto } from '@/crypto';
import { fromBase64, toBase64 } from '@/lib/bytes';

export type NewDeviceProgress =
  | { state: 'waiting' }
  | { state: 'joined'; sas: string }
  | { state: 'done'; session: SessionResponse; keys: AccountKeys; accountKey: AccountKey };

/** The device being added: shows a code, then receives the account key. */
export class NewDeviceFlow {
  private keypair: PairingKeypair | undefined;
  private channel: PairingChannel | undefined;

  private constructor(
    private readonly client: SyncClient,
    private readonly pairingCode: PairingCode,
    private readonly secret: string,
    keypair: PairingKeypair,
  ) {
    this.keypair = keypair;
  }

  static async start(serverUrl: string, device: NewDevice): Promise<NewDeviceFlow> {
    await initCrypto();
    const client = new SyncClient(serverUrl);
    const keypair = PairingKeypair.generate();
    const created = await client.pairingCreate(toBase64(keypair.publicKey()), device);
    return new NewDeviceFlow(client, new PairingCode(created.channel_id), created.secret, keypair);
  }

  /** What the user types (or scans) on the existing device. */
  get code(): string {
    return this.pairingCode.toString();
  }

  async poll(): Promise<NewDeviceProgress> {
    const view = await this.client.pairingPoll(this.pairingCode.channelId(), this.secret);
    if (!this.channel) {
      if (!view.existing_public_key) return { state: 'waiting' };
      const keypair = this.keypair!;
      this.keypair = undefined;
      // finish() consumes the keypair.
      this.channel = keypair.finish(true, this.pairingCode, fromBase64(view.existing_public_key));
    }
    if (view.sealed && view.session && view.keys) {
      const accountKey = AccountKey.fromBytes(this.channel.open(fromBase64(view.sealed)));
      return { state: 'done', session: view.session, keys: view.keys, accountKey };
    }
    return { state: 'joined', sas: this.channel.sas() };
  }

  dispose(): void {
    this.keypair?.free();
    this.channel?.free();
    this.pairingCode.free();
  }
}

/** The signed-in device approving a new one. */
export class ApprovalFlow {
  private constructor(
    private readonly client: SyncClient,
    private readonly pairingCode: PairingCode,
    private readonly channel: PairingChannel,
    readonly newDevice: NewDevice,
  ) {}

  static async join(client: SyncClient, code: string): Promise<ApprovalFlow> {
    await initCrypto();
    let pairingCode: PairingCode;
    try {
      pairingCode = PairingCode.parse(code.trim());
    } catch {
      throw new Error('That is not a valid pairing code');
    }
    const keypair = PairingKeypair.generate();
    const joined = await client.pairingJoin(pairingCode.channelId(), toBase64(keypair.publicKey()));
    const channel = keypair.finish(false, pairingCode, fromBase64(joined.new_public_key));
    return new ApprovalFlow(client, pairingCode, channel, joined.new_device);
  }

  /** Must match the code on the new device. */
  get sas(): string {
    return this.channel.sas();
  }

  async approve(accountKey: AccountKey): Promise<void> {
    await this.client.pairingComplete(this.pairingCode.channelId(), toBase64(this.channel.seal(accountKey.toBytes())));
  }

  dispose(): void {
    this.channel.free();
    this.pairingCode.free();
  }
}
