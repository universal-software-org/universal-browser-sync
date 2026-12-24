// How long the push channel may stay quiet. Every keepalive costs about 100 bytes on the wire and wakes
// the network, but proxies and routers drop a connection that is quiet for longer than they allow: often
// a minute, sometimes many. So start below a minute, and wait longer once this network proves to allow it.
import { keepaliveItem } from '@/lib/storage';

/** What to ask of the server, in ms, from careful to relaxed. */
export const GAPS_MS = [45_000, 90_000, 180_000] as const;
/** After this many quiet gaps in a row that ended in a keepalive, try the next longer one. */
const PROOFS = 3;
/** A gap that lost the connection isn't tried again for this long: by then the network may be another. */
const AVOID_MS = 24 * 3600_000;

export interface KeepaliveState {
  /** Index into `GAPS_MS`. */
  step: number;
  /** A step that lost the connection, and when. */
  lost?: { step: number; at: number };
}

export class Keepalive {
  private proofs = 0;

  constructor(
    private state: KeepaliveState = { step: 0 },
    private readonly save: (state: KeepaliveState) => void = () => undefined,
  ) {}

  /** As learned earlier; the background stops and starts often. */
  static async load(): Promise<Keepalive> {
    return new Keepalive(await keepaliveItem.getValue(), (state) => void keepaliveItem.setValue(state));
  }

  get ms(): number {
    return GAPS_MS[this.state.step] ?? GAPS_MS[0];
  }

  /** A keepalive came after `quietMs` without anything. True if the server should now wait longer. */
  survived(quietMs: number): boolean {
    // Sooner than asked for says nothing about what the network allows.
    if (quietMs < this.ms * 0.9) return false;
    this.proofs += 1;
    const next = this.state.step + 1;
    if (this.proofs < PROOFS || next >= GAPS_MS.length) return false;
    const { lost } = this.state;
    if (lost && next >= lost.step && Date.now() - lost.at < AVOID_MS) return false;
    this.change({ step: next });
    return true;
  }

  /** The connection was lost after `quietMs`: if the next shorter gap would have kept it, go back to that. */
  lost(quietMs: number): void {
    this.proofs = 0;
    const { step } = this.state;
    if (step === 0 || quietMs <= GAPS_MS[step - 1]!) return;
    this.change({ step: step - 1, lost: { step, at: Date.now() } });
  }

  private change(state: KeepaliveState): void {
    this.proofs = 0;
    this.state = state;
    this.save(state);
  }
}
