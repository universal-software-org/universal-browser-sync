// Property tests for history sync: random devices visit and delete a few pages, sync in random order
// and are stopped partway through syncs, against the real server. The test reads what crosses the
// server, so it knows which deletions each device has received. It checks that:
// - no device uploads a visit nobody made (such as Chrome's stand-ins);
// - no device that has applied a deletion brings back what it covered;
// - no visit that nobody deleted is lost;
// - syncing settles.
//
// One record per page has limits that the checks allow for. A visit made after a deletion replaces
// the deletion on the server, so a device that never received it can bring old visits back
// ("revived"). And a deletion uploaded over visits made after it leaves them only on the devices that
// already had them ("stranded").
//
// UBS_PROPERTY_RUNS sets how many cases run (default 20). A failure prints a seed and path;
// replay it with UBS_PROPERTY_SEED and UBS_PROPERTY_PATH.
import fc from 'fast-check';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { HistoryRecord } from '@/collections/history';
import { decodeJson } from '@/lib/bytes';
import type { RecordApi } from '@/sync/engine';

import { addDevice, signupDevice, type TestDevice } from './helpers';
import { browserDevice } from './history-profile';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 20);
const SEED = process.env.UBS_PROPERTY_SEED;
const PATH = process.env.UBS_PROPERTY_PATH;

const MIN = 60_000;
/** Between steps; more than the clock difference a deletion allows for. */
const TICK = 10 * MIN;
const SKEW = 5 * MIN;
// Few pages, so that devices meet on them.
const URLS = ['https://a.example/', 'https://b.example/'];

type Kind = 'firefox' | 'chrome';
type Call = 'addUrl' | 'deleteUrl' | 'getRecords' | 'uploadRecords';
type Step = { d: number } & (
  | { k: 'visit'; url: number }
  | { k: 'delete'; url: number }
  | { k: 'sync' }
  // Stopped just before or just after the sync's first or second call of one kind.
  | { k: 'stopped'; call: Call; nth: number; performed: boolean }
);

function scenario(devices: number) {
  const d = fc.nat({ max: devices - 1 });
  const url = fc.nat({ max: URLS.length - 1 });
  const step: fc.Arbitrary<Step> = fc.oneof(
    { arbitrary: fc.record({ d, k: fc.constant('visit' as const), url }), weight: 3 },
    { arbitrary: fc.record({ d, k: fc.constant('delete' as const), url }), weight: 2 },
    { arbitrary: fc.record({ d, k: fc.constant('sync' as const) }), weight: 4 },
    {
      arbitrary: fc.record({
        d,
        k: fc.constant('stopped' as const),
        // Mostly the calls that change the browser's history, where half-done work hurts.
        call: fc.constantFrom<Call>('addUrl', 'addUrl', 'deleteUrl', 'deleteUrl', 'getRecords', 'uploadRecords'),
        nth: fc.nat({ max: 1 }),
        performed: fc.boolean(),
      }),
      weight: 3,
    },
  );
  // Two short histories that random single steps rarely line up, with anything around them.
  const stop = fc.record({
    call: fc.constantFrom<Call>('addUrl', 'deleteUrl'),
    nth: fc.nat({ max: 1 }),
    performed: fc.boolean(),
  });
  /** One device deletes a page that another, not having heard, visits and then syncs, stopped. */
  const deletedElsewhere = fc.tuple(d, d, url, stop).map(([d, e, url, stop]): Step[] => [
    { d, k: 'visit', url },
    { d, k: 'sync' },
    { d: e, k: 'sync' },
    { d, k: 'delete', url },
    { d, k: 'sync' },
    { d: e, k: 'visit', url },
    { d: e, k: 'stopped', ...stop },
  ]);
  /** A device is stopped while taking in a page, and then the page is deleted there. */
  const deletedAfterStop = fc.tuple(d, d, url, stop).map(([d, e, url, stop]): Step[] => [
    { d, k: 'visit', url },
    { d, k: 'sync' },
    { d: e, k: 'stopped', ...stop },
    { d: e, k: 'delete', url },
  ]);
  return fc.record({
    kinds: fc.array(fc.constantFrom<Kind>('chrome', 'firefox'), { minLength: devices, maxLength: devices }),
    steps: fc
      .array(fc.oneof({ arbitrary: step.map((s) => [s]), weight: 8 }, deletedElsewhere, deletedAfterStop), {
        maxLength: 24,
      })
      .map((blocks) => blocks.flat()),
  });
}
type Scenario = typeof scenario extends (n: number) => fc.Arbitrary<infer S> ? S : never;

interface Deletion {
  url: string;
  at: number;
}

/** What the test knows: the visits people made, their deletions, and what the server was told. */
class Oracle {
  readonly made = new Map<string, Set<number>>(URLS.map((u) => [u, new Set()]));
  readonly deletions: Deletion[] = [];
  /** Per device, the latest deletion of each URL it made or received. */
  readonly knows: Array<Map<string, number>>;
  /** Per device, deletions downloaded by the running sync, which may not have applied them yet. */
  private readonly pending: Deletion[][];
  private readonly server = new Map<string, HistoryRecord>();
  readonly revived = new Set<number>();
  readonly stranded = new Set<number>();

  constructor(devices: number) {
    this.knows = Array.from({ length: devices }, () => new Map());
    this.pending = Array.from({ length: devices }, () => []);
  }

  learn(d: number, url: string, at: number): void {
    this.knows[d]!.set(url, Math.max(at, this.knows[d]!.get(url) ?? 0));
  }

  downloaded(d: number, url: string, at: number): void {
    this.pending[d]!.push({ url, at });
  }

  /** The sync got as far as uploading or finishing, so it applied what it downloaded. */
  applied(d: number): void {
    for (const { url, at } of this.pending[d]!.splice(0)) this.learn(d, url, at);
  }

  /** The sync was stopped. If its deletions are replaced on the server before the next one, the
   *  device never applies them: as good as not received. */
  stopped(d: number): void {
    this.pending[d] = [];
  }

  /** Whether a visit is one that a deletion this device knows of covers. */
  covered(d: number, url: string, visit: number): boolean {
    const at = this.knows[d]!.get(url);
    return at !== undefined && visit <= at + SKEW && !this.revived.has(visit);
  }

  uploaded(d: number, record: HistoryRecord): void {
    const before = this.server.get(record.url);
    this.server.set(record.url, record);
    if (record.deleted) {
      for (const t of before?.visits ?? []) if (t > record.deletedAt! + SKEW) this.stranded.add(t);
      return;
    }
    for (const t of record.visits) {
      expect(this.made.get(record.url), `device ${d} uploaded a visit to ${record.url} nobody made`).toContain(t);
      expect(this.covered(d, record.url, t), `device ${d} uploaded a deleted visit to ${record.url}`).toBe(false);
      if (this.deletions.some((x) => x.url === record.url && t <= x.at + SKEW)) this.revived.add(t);
    }
  }
}

/** The server, telling the oracle what goes each way. */
function watched(device: TestDevice, d: number, oracle: Oracle, call: <T>(c: Call, f: () => Promise<T>) => Promise<T>) {
  const read = (id: string, schema: number, payload: Uint8Array): HistoryRecord => {
    const keys = device.key.collection('history');
    try {
      return decodeJson<HistoryRecord>(keys.decrypt(id, schema, payload));
    } finally {
      keys.free();
    }
  };
  const api: RecordApi = {
    getRecords: (collection, query) =>
      call('getRecords', async () => {
        const page = await device.client.getRecords(collection, query);
        for (const r of page.records) {
          const record = read(r.id, r.schema, r.payload);
          if (record.deleted) oracle.downloaded(d, record.url, record.deletedAt!);
        }
        return page;
      }),
    uploadRecords: (collection, records, since) => {
      oracle.applied(d);
      return call('uploadRecords', async () => {
        const result = await device.client.uploadRecords(collection, records, since);
        for (const r of records) oracle.uploaded(d, read(r.id, r.schema, r.payload));
        return result;
      });
    },
  };
  return api;
}

function simulated(device: TestDevice, d: number, kind: Kind, oracle: Oracle) {
  let plan: { call: Call; left: number; performed: boolean; stop(): void } | null = null;
  /** Runs one call to the browser or the server, unless the extension is stopped at it. */
  async function call<T>(name: Call, run: () => Promise<T>): Promise<T> {
    if (!plan || plan.call !== name || plan.left-- > 0) return run();
    const { performed, stop } = plan;
    plan = null;
    if (performed) await run();
    stop();
    return new Promise<never>(() => undefined);
  }
  const profile = browserDevice(device, kind, `p${d}`, { api: watched(device, d, oracle, call) });
  const history = profile.history;
  const addUrl = history.addUrl.bind(history);
  const deleteUrl = history.deleteUrl.bind(history);
  history.addUrl = (details) => call('addUrl', () => addUrl(details));
  history.deleteUrl = (details) => call('deleteUrl', () => deleteUrl(details));

  return {
    ...profile,
    kind,
    history,
    /** The person deletes a page, not the extension. */
    delete: (url: string) => deleteUrl({ url }),
    async sync() {
      const result = await profile.sync();
      oracle.applied(d);
      return result;
    },
    async syncStoppedAt(at: Call, nth: number, performed: boolean): Promise<void> {
      let stop!: () => void;
      const stopped = new Promise<true>((resolve) => (stop = () => resolve(true)));
      plan = { call: at, left: nth, performed, stop };
      const sync = profile.sync().then(() => false);
      if (await Promise.race([sync, stopped])) {
        profile.restart();
        oracle.stopped(d);
      } else oracle.applied(d);
      plan = null;
    },
  };
}

async function run(s: Scenario): Promise<void> {
  let clock = Date.now() - 2 * 24 * 60 * MIN;
  vi.useFakeTimers({ toFake: ['Date'] });
  const tick = () => vi.setSystemTime((clock += TICK));
  tick();

  const first = await signupDevice();
  const accounts = [first, ...(await Promise.all(s.kinds.slice(1).map(() => addDevice(first))))];
  const oracle = new Oracle(accounts.length);
  const profiles = accounts.map((a, d) => simulated(a, d, s.kinds[d]!, oracle));

  for (const step of s.steps) {
    tick();
    const p = profiles[step.d]!;
    if (step.k === 'visit') {
      const url = URLS[step.url]!;
      oracle.made.get(url)!.add(clock);
      await p.visit(url, clock);
    } else if (step.k === 'delete') {
      const url = URLS[step.url]!;
      // A browser only offers to delete pages it has.
      if (!p.history.visits.has(url)) continue;
      oracle.deletions.push({ url, at: clock });
      oracle.learn(step.d, url, clock);
      await p.delete(url);
    } else if (step.k === 'sync') await p.sync();
    else await p.syncStoppedAt(step.call, step.nth, step.performed);
  }

  // Sync round after round until one changes nothing.
  let rounds = 0;
  for (let quiet = false; !quiet; rounds++) {
    if (rounds >= profiles.length + 3) throw new Error(`still syncing changes after ${rounds} rounds`);
    quiet = true;
    for (const p of profiles) {
      tick();
      const r = await p.sync();
      if (r.uploaded || r.downloaded) quiet = false;
    }
  }

  for (const [d, p] of profiles.entries()) {
    for (const url of URLS) {
      const held = p.history.visits.get(url) ?? [];
      // Chrome also holds stand-ins, stamped when it was told of the page.
      for (const t of held.filter((t) => oracle.made.get(url)!.has(t))) {
        expect(oracle.covered(d, url, t), `device ${d} still holds a deleted visit to ${url}`).toBe(false);
      }
      const made = [...oracle.made.get(url)!];
      // Once all its visits are deleted, a page is gone, stand-ins included.
      if (made.every((t) => oracle.covered(d, url, t))) {
        expect(held, `device ${d} still has ${url}, all of whose visits were deleted`).toEqual([]);
      }
      for (const t of made) {
        if (oracle.stranded.has(t) || oracle.deletions.some((x) => x.url === url && t <= x.at + SKEW)) continue;
        if (p.kind === 'firefox') {
          expect(held, `device ${d} lost a visit to ${url}, which no deletion covers`).toContain(t);
        } else {
          expect(held.length, `device ${d} lost ${url}, which no deletion covers`).toBeGreaterThan(0);
        }
      }
    }
  }
}

describe('history sync, random visits, deletions and interruptions', () => {
  afterEach(() => vi.useRealTimers());

  it.each([2, 3])(
    '%i devices keep what nobody deleted and nothing that was',
    async (devices) => {
      await fc.assert(
        fc.asyncProperty(scenario(devices), async (s) => {
          try {
            await run(s);
          } finally {
            vi.useRealTimers();
          }
        }),
        SEED ? { seed: Number(SEED), path: PATH, endOnFailure: true } : { numRuns: RUNS },
      );
    },
    RUNS * 10_000,
  );
});
