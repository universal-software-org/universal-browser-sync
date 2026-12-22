// Model-based ITF trace conformance test: replays Quint-generated traces from
// `docs/models/sync_model.qnt` step-by-step against the REAL `SyncEngine`
// (`extension/src/sync/engine.ts`) with real WASM encryption (`AccountKey`).
//
// If `engine.ts` (or the merge/reconcile/forgetRemote protocol) ever drifts from the
// locked Quint specification, this test fails on the exact diverging step.
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { describe, expect, it } from 'vitest';

import { ApiError, type RecordPage, type RecordQuery, type RecordUpload, type UploadResult } from '@/api/client';
import { AccountKey } from '@/crypto';
import {
  type Collection,
  type Cursor,
  type CursorStore,
  type Incoming,
  type Outgoing,
  type RecordApi,
  SyncEngine,
} from '@/sync/engine';

const HERE = dirname(fileURLToPath(import.meta.url));
const TRACES_DIR = process.env.UBS_ITF_TRACES_DIR ?? resolve(HERE, '../../docs/models/traces');

const IDS = [0, 1] as const;
const GONE = 0;
const NONE = -1;

// ---- ITF JSON decoding helpers ----

interface ItfBigInt {
  '#bigint': string;
}
interface ItfMap<K, V> {
  '#map': [K, V][];
}
interface ItfOption<T> {
  tag: 'Some' | 'None';
  value: T;
}

function num(v: ItfBigInt | number): number {
  return typeof v === 'number' ? v : Number(v['#bigint']);
}

function mapToRecord<V>(m: ItfMap<ItfBigInt, V>): Record<number, V> {
  const out: Record<number, V> = {};
  for (const [k, v] of m['#map']) out[num(k)] = v;
  return out;
}

function intMap(m: ItfMap<ItfBigInt, ItfBigInt>): [number, number] {
  const r = mapToRecord(m);
  return [num(r[0]!), num(r[1]!)];
}

interface ItfCursor {
  present: boolean;
  since: ItfBigInt;
  last: ItfBigInt;
  complete: boolean;
  full: boolean;
  epoch: ItfBigInt;
  read_before: ItfBigInt;
}

interface ItfDevice {
  local: ItfMap<ItfBigInt, ItfBigInt>;
  mirror: ItfMap<ItfBigInt, ItfBigInt>;
  staged: ItfMap<ItfBigInt, ItfBigInt>;
  cursor: ItfCursor;
  phase: 'idle' | 'pull' | 'collect' | 'upload';
}

interface ItfServerRec {
  present: boolean;
  ts: ItfBigInt;
  v: ItfBigInt;
}

interface ItfServer {
  recs: ItfMap<ItfBigInt, ItfServerRec>;
  last: ItfBigInt;
  purged: ItfBigInt;
  restored: ItfBigInt;
  epoch: ItfBigInt;
}

interface ItfState {
  'mbt::actionTaken': string;
  'mbt::nondetPicks': {
    n: ItfOption<ItfBigInt>;
    i: ItfOption<ItfBigInt>;
  };
  'sync_model::sync_model_core::devices': ItfMap<ItfBigInt, ItfDevice>;
  'sync_model::sync_model_core::server': ItfServer;
  'sync_model::sync_model_core::lost_record': boolean;
}

interface ItfTrace {
  states: ItfState[];
}

// ---- Real-protocol in-memory server ----

interface StoredRec {
  id: string;
  modified: number;
  schema: number;
  deleted: boolean;
  payload: Uint8Array;
  v: number; // plain value shadow for conformance assertion
}

class ModelServer {
  recs: (StoredRec | null)[] = [null, null];
  last = 0;
  purged = 0;
  restored = 0;
  epoch = 1;
  private clock = 0;
  backup: { recs: (StoredRec | null)[]; last: number; purged: number } | null = null;

  getPage(query: RecordQuery): RecordPage {
    const since = query.since ?? 0;
    const eligible = this.recs
      .filter((r): r is StoredRec => r !== null && r.modified > since)
      .sort((a, b) => a.modified - b.modified || a.id.localeCompare(b.id));
    const limit = query.limit ?? 1;
    const page = eligible.slice(0, limit);
    const hasMore = eligible.length > limit;
    const lastInPage = page.at(-1);
    return {
      records: page.map((r) => ({
        id: r.id,
        modified: r.modified,
        schema: r.schema,
        deleted: r.deleted,
        payload: r.payload,
      })),
      next: hasMore && lastInPage ? { since: lastInPage.modified, after_id: lastInPage.id } : null,
      last_modified: this.last,
      tombstones_purged_until: this.purged,
      restored_until: this.restored,
      epoch: `e${this.epoch}`,
    };
  }

  upload(records: RecordUpload[], ifUnmodifiedSince: number | undefined, plainValues: number[]): UploadResult {
    if (ifUnmodifiedSince !== undefined && ifUnmodifiedSince !== this.last) {
      throw new ApiError(412, 'precondition_failed', 'precondition failed');
    }
    const ts = ++this.clock;
    for (let idx = 0; idx < records.length; idx++) {
      const r = records[idx]!;
      const recIdx = Number(r.id.slice(1));
      this.recs[recIdx] = {
        id: r.id,
        modified: ts,
        schema: r.schema,
        deleted: r.deleted,
        payload: r.payload,
        v: plainValues[idx]!,
      };
    }
    this.last = ts;
    return { modified: ts };
  }

  purge(i: number): void {
    const target = this.recs[i];
    if (!target || !target.deleted) throw new Error(`purge(${i}) on non-tombstone`);
    const cutoff = target.modified;
    for (const j of IDS) {
      const r = this.recs[j];
      if (r && r.deleted && r.modified <= cutoff) this.recs[j] = null;
    }
    this.purged = Math.max(this.purged, cutoff);
  }

  takeBackup(): void {
    this.backup = {
      recs: this.recs.map((r) => (r ? { ...r } : null)),
      last: this.last,
      purged: this.purged,
    };
  }

  restore(): void {
    if (!this.backup) throw new Error('restore without backup');
    this.recs = this.backup.recs.map((r) => (r ? { ...r } : null));
    this.last = this.backup.last;
    this.purged = this.backup.purged;
    this.restored = this.backup.last;
    this.epoch += 1;
  }
}

// ---- Coroutine-gated device driving the REAL SyncEngine ----

class InterruptedError extends Error {
  constructor() {
    super('device stopped');
  }
}

type GateKind = 'pull' | 'collect' | 'upload';
type GateResolution = { mode: 'normal' | 'lost-response'; uploadOrder?: number[] };

interface PendingGate {
  kind: GateKind;
  resolve: (r: GateResolution) => void;
  reject: (err: Error) => void;
}

class RealEngineDevice {
  local: [number, number] = [GONE, GONE];
  mirror: [number, number] = [GONE, GONE];
  staged: [number, number] = [NONE, NONE];
  cursor: Cursor | undefined = undefined;
  phase: 'idle' | 'pull' | 'collect' | 'upload' = 'idle';

  private readonly engine: SyncEngine;
  private readonly collection: Collection;
  private pendingGate: PendingGate | null = null;
  private gateReadyResolve: (() => void) | null = null;
  private syncPromise: Promise<void> | null = null;
  private skipNextCollectGate = false;
  private nextUploadOrder: number[] = [];
  private lastOutgoingValues = new Map<string, number>();

  constructor(
    readonly id: number,
    private readonly server: ModelServer,
    accountKey: AccountKey,
  ) {
    const cursors: CursorStore = {
      get: async () => (this.cursor ? { ...this.cursor } : undefined),
      set: async (_name, c) => {
        this.cursor = { ...c };
      },
    };

    const api: RecordApi = {
      getRecords: async (_col, query) => {
        await this.pauseAt('pull');
        return this.server.getPage(query);
      },
      uploadRecords: async (_col, records, ifUnmodifiedSince) => {
        const res = await this.pauseAt('upload');
        const plain = records.map((r) => (r.deleted ? GONE : (this.lastOutgoingValues.get(r.id) ?? GONE)));
        const result = this.server.upload(records, ifUnmodifiedSince, plain);
        if (res.mode === 'lost-response') throw new InterruptedError();
        return result;
      },
    };

    // Collection implementing the exact bookmarks merge / reconcile / forgetRemote / discardIncoming contract.
    this.collection = {
      name: 'bookmarks',
      schema: 1,
      discardIncoming: async () => {
        this.staged = [NONE, NONE];
      },
      forgetRemote: async () => {
        this.mirror = [GONE, GONE];
      },
      applyIncoming: async (records: Incoming[]) => {
        for (const r of records) {
          const i = Number(r.id.slice(1));
          this.staged[i] = r.deleted ? GONE : (r.data as { v: number }).v;
        }
      },
      reconcile: async (live: Set<string>, deleted: Set<string>) => {
        const missing = IDS.filter((i) => this.mirror[i] !== GONE && !live.has(`r${i}`) && !deleted.has(`r${i}`));
        const mirroredCount = IDS.filter((i) => this.mirror[i] !== GONE).length;
        if (missing.length > 0 && missing.length === mirroredCount) {
          for (const i of missing) this.mirror[i] = GONE;
        } else {
          for (const i of missing) this.staged[i] = GONE;
        }
      },
      collectOutgoing: async (): Promise<Outgoing[]> => {
        if (this.skipNextCollectGate) {
          this.skipNextCollectGate = false;
        } else {
          const res = await this.pauseAt('collect');
          if (res.uploadOrder) this.nextUploadOrder = res.uploadOrder;
        }
        // applyStaged
        for (const i of IDS) {
          const inc = this.staged[i];
          if (inc === NONE) continue;
          const here = this.local[i];
          const was = this.mirror[i];
          if (inc === GONE) {
            if (here === was) this.local[i] = GONE;
          } else if (here === was || (here === GONE && inc !== was)) {
            this.local[i] = inc;
          }
          this.mirror[i] = inc;
        }
        this.staged = [NONE, NONE];

        // diff
        const dirty = IDS.filter((i) => this.local[i] !== this.mirror[i]);
        const ordered = [
          ...this.nextUploadOrder.filter((i) => dirty.includes(i as 0 | 1)),
          ...dirty.filter((i) => !this.nextUploadOrder.includes(i)),
        ];
        this.nextUploadOrder = [];
        this.lastOutgoingValues.clear();
        return ordered.map((i) => {
          const v = this.local[i as 0 | 1];
          this.lastOutgoingValues.set(`r${i}`, v);
          return { id: `r${i}`, data: v === GONE ? null : { v } };
        });
      },
      onUploaded: async (records: Outgoing[]) => {
        for (const r of records) {
          const i = Number(r.id.slice(1));
          this.mirror[i] = r.data === null ? GONE : (r.data as { v: number }).v;
        }
      },
    };

    this.engine = new SyncEngine(
      api,
      accountKey,
      cursors,
      { pageSize: 1, batchSize: 1, maxConflictRetries: 100 },
      `itf-dev-${id}`,
    );
  }

  private pauseAt(kind: GateKind): Promise<GateResolution> {
    this.phase = kind;
    return new Promise<GateResolution>((resolve, reject) => {
      this.pendingGate = { kind, resolve, reject };
      this.gateReadyResolve?.();
      this.gateReadyResolve = null;
    });
  }

  private waitForPauseOrIdle(): Promise<void> {
    if (this.pendingGate !== null || this.syncPromise === null) return Promise.resolve();
    return new Promise<void>((resolve) => {
      this.gateReadyResolve = resolve;
    });
  }

  async startSync(uploadFirst: boolean, uploadOrder: number[]): Promise<void> {
    this.skipNextCollectGate = uploadFirst;
    this.nextUploadOrder = uploadOrder;
    const done = this.engine
      .sync(this.collection, { uploadFirst })
      .then(() => undefined)
      .catch((err) => {
        if (!(err instanceof InterruptedError)) throw err;
      })
      .finally(() => {
        this.phase = 'idle';
        this.syncPromise = null;
        this.pendingGate = null;
        this.gateReadyResolve?.();
        this.gateReadyResolve = null;
      });
    this.syncPromise = done;
    await this.waitForPauseOrIdle();
  }

  async advance(expectedKind: GateKind, resolution: GateResolution = { mode: 'normal' }): Promise<void> {
    const gate = this.pendingGate;
    if (!gate || gate.kind !== expectedKind) {
      throw new Error(`Device ${this.id}: expected gate '${expectedKind}', got '${gate?.kind ?? 'none'}'`);
    }
    this.pendingGate = null;
    gate.resolve(resolution);
    await this.waitForPauseOrIdle();
  }

  async stop(): Promise<void> {
    const gate = this.pendingGate;
    if (!gate) throw new Error(`Device ${this.id}: stop() called while idle`);
    this.pendingGate = null;
    gate.reject(new InterruptedError());
    await this.syncPromise;
  }
}

/** Looks ahead in the trace to find the order in which device `n` uploads records during its upcoming upload phase. */
function peekUploadOrder(states: ItfState[], fromIdx: number, n: number): number[] {
  const order: number[] = [];
  for (let k = fromIdx + 1; k < states.length; k++) {
    const s = states[k]!;
    const act = s['mbt::actionTaken'];
    const devN = s['mbt::nondetPicks'].n.tag === 'Some' ? num(s['mbt::nondetPicks'].n.value) : -1;
    if (devN !== n) continue;
    if (act === 'upload_record' || act === 'upload_record_lost_response') {
      const i = num(s['mbt::nondetPicks'].i.value);
      if (!order.includes(i)) order.push(i);
    } else if (act === 'upload_412' || act === 'stop_device' || act === 'start_sync' || act === 'step_pull') {
      break;
    }
  }
  return order;
}

function assertConformance(
  stepIdx: number,
  action: string,
  server: ModelServer,
  devices: [RealEngineDevice, RealEngineDevice],
  itf: ItfState,
) {
  const expectedServer = itf['sync_model::sync_model_core::server'];
  expect(server.epoch, `step ${stepIdx} (${action}): server.epoch`).toBe(num(expectedServer.epoch));
  const expRecs = mapToRecord(expectedServer.recs);
  for (const i of IDS) {
    const exp = expRecs[i]!;
    const actual = server.recs[i];
    expect(actual !== null, `step ${stepIdx} (${action}): server.recs[${i}].present`).toBe(exp.present);
    if (actual && exp.present) {
      expect(actual.v, `step ${stepIdx} (${action}): server.recs[${i}].v`).toBe(num(exp.v));
    }
  }

  const expectedDevices = mapToRecord(itf['sync_model::sync_model_core::devices']);
  for (const n of [0, 1] as const) {
    const exp = expectedDevices[n]!;
    const dev = devices[n];
    expect(dev.phase, `step ${stepIdx} (${action}): dev[${n}].phase`).toBe(exp.phase);
    expect(dev.local, `step ${stepIdx} (${action}): dev[${n}].local`).toEqual(intMap(exp.local));
    expect(dev.mirror, `step ${stepIdx} (${action}): dev[${n}].mirror`).toEqual(intMap(exp.mirror));
    expect(dev.staged, `step ${stepIdx} (${action}): dev[${n}].staged`).toEqual(intMap(exp.staged));

    expect(dev.cursor !== undefined, `step ${stepIdx} (${action}): dev[${n}].cursor.present`).toBe(exp.cursor.present);
    if (dev.cursor && exp.cursor.present) {
      expect(dev.cursor.complete, `step ${stepIdx} (${action}): dev[${n}].cursor.complete`).toBe(exp.cursor.complete);
      expect(Boolean(dev.cursor.full), `step ${stepIdx} (${action}): dev[${n}].cursor.full`).toBe(exp.cursor.full);
      const actualEpoch = dev.cursor.epoch ? Number(dev.cursor.epoch.slice(1)) : 0;
      expect(actualEpoch, `step ${stepIdx} (${action}): dev[${n}].cursor.epoch`).toBe(num(exp.cursor.epoch));
      expect(dev.cursor.since === 0, `step ${stepIdx} (${action}): dev[${n}].cursor.since==0`).toBe(
        num(exp.cursor.since) === 0,
      );
      expect(dev.cursor.lastModified === server.last, `step ${stepIdx} (${action}): dev[${n}].cursor.atLatest`).toBe(
        num(exp.cursor.last) === num(expectedServer.last),
      );
      expect((dev.cursor.readBefore ?? 0) > 0, `step ${stepIdx} (${action}): dev[${n}].cursor.hasReadBefore`).toBe(
        num(exp.cursor.read_before) > 0,
      );
    }
  }
}

describe('Quint sync_model.qnt ITF trace conformance against real SyncEngine', () => {
  const traceFiles = readdirSync(TRACES_DIR)
    .filter((f) => f.endsWith('.itf.json'))
    .sort();

  const actionsCovered = new Set<string>();

  it('has ITF traces to replay', () => {
    expect(traceFiles.length).toBeGreaterThanOrEqual(10);
  });

  for (const file of traceFiles) {
    it(`replays ${file} step-by-step with exact state conformance`, async () => {
      const trace: ItfTrace = JSON.parse(readFileSync(resolve(TRACES_DIR, file), 'utf8'));
      const accountKey = AccountKey.generate();
      const server = new ModelServer();
      const devices: [RealEngineDevice, RealEngineDevice] = [
        new RealEngineDevice(0, server, accountKey),
        new RealEngineDevice(1, server, accountKey),
      ];

      try {
        assertConformance(0, 'init', server, devices, trace.states[0]!);

        for (let idx = 1; idx < trace.states.length; idx++) {
          const state = trace.states[idx]!;
          const action = state['mbt::actionTaken'];
          const picks = state['mbt::nondetPicks'];
          const n = (picks.n.tag === 'Some' ? num(picks.n.value) : 0) as 0 | 1;
          const i = (picks.i.tag === 'Some' ? num(picks.i.value) : 0) as 0 | 1;
          actionsCovered.add(action);

          switch (action) {
            case 'create_record':
              devices[n].local[i] = 1;
              break;
            case 'edit_record':
              devices[n].local[i] = devices[n].local[i] === 1 ? 2 : 1;
              break;
            case 'delete_record':
              devices[n].local[i] = GONE;
              break;
            case 'start_sync':
              await devices[n].startSync(false, []);
              break;
            case 'start_sync_upload_first':
              await devices[n].startSync(true, peekUploadOrder(trace.states, idx, n));
              break;
            case 'stop_device':
              await devices[n].stop();
              break;
            case 'step_pull':
              await devices[n].advance('pull');
              break;
            case 'step_collect':
              await devices[n].advance('collect', {
                mode: 'normal',
                uploadOrder: peekUploadOrder(trace.states, idx, n),
              });
              break;
            case 'upload_412':
              await devices[n].advance('upload');
              break;
            case 'upload_record':
              await devices[n].advance('upload', { mode: 'normal' });
              break;
            case 'upload_record_lost_response':
              await devices[n].advance('upload', { mode: 'lost-response' });
              break;
            case 'server_purge':
              server.purge(i);
              break;
            case 'server_backup':
              server.takeBackup();
              break;
            case 'server_restore':
              server.restore();
              break;
            default:
              throw new Error(`Unknown Quint action: ${action}`);
          }

          assertConformance(idx, action, server, devices, state);
        }
      } finally {
        for (const d of devices) {
          if (d.phase !== 'idle') await d.stop();
        }
        accountKey.free();
      }
    });
  }

  it('exercised all 14 protocol actions from sync_model.qnt', () => {
    const expected = [
      'create_record',
      'delete_record',
      'edit_record',
      'server_backup',
      'server_purge',
      'server_restore',
      'start_sync',
      'start_sync_upload_first',
      'step_collect',
      'step_pull',
      'stop_device',
      'upload_412',
      'upload_record',
      'upload_record_lost_response',
    ];
    expect([...actionsCovered].sort()).toEqual(expected);
  });
});
