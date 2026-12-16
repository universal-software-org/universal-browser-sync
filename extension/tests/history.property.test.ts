// Property tests for history sync: random devices visit and delete a few pages, sync in random order
// and are stopped partway through syncs, against the real server. The test reads what crosses the
// server. It checks that:
// - no device uploads a visit nobody made (such as Chrome's stand-ins);
// - the server's record never forgets a deletion, nor drops a visit made after one;
// - every device ends up without the deleted visits, and with all the others;
// - syncing settles.
//
// UBS_PROPERTY_RUNS sets how many cases run (default 100). A failure prints a seed and path;
// replay it with UBS_PROPERTY_SEED and UBS_PROPERTY_PATH.
import fc from 'fast-check';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { HistoryRecord } from '@/collections/history';
import { decodeJson } from '@/lib/bytes';
import type { RecordApi } from '@/sync/engine';

import { addDevice, signupDevice, type TestDevice } from './helpers';
import { browserDevice } from './history-profile';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 100);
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
  private readonly server = new Map<string, HistoryRecord>();

  deleted(url: string, visit: number): boolean {
    return this.deletions.some((x) => x.url === url && visit <= x.at + SKEW);
  }

  uploaded(d: number, record: HistoryRecord): void {
    const { url, visits, deletedAt = 0 } = record;
    const before = this.server.get(url);
    this.server.set(url, record);
    expect(deletedAt, `device ${d} forgot a deletion of ${url}`).toBeGreaterThanOrEqual(before?.deletedAt ?? 0);
    const covered = (t: number) => deletedAt > 0 && t <= deletedAt + SKEW;
    for (const t of visits) {
      expect(this.made.get(url), `device ${d} uploaded a visit to ${url} nobody made`).toContain(t);
      expect(covered(t), `device ${d} uploaded a deleted visit to ${url}`).toBe(false);
    }
    for (const t of before?.visits ?? []) {
      if (!covered(t)) expect(visits, `device ${d} dropped a visit to ${url} from the server`).toContain(t);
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
    getRecords: (collection, query) => call('getRecords', () => device.client.getRecords(collection, query)),
    uploadRecords: (collection, records, since) =>
      call('uploadRecords', async () => {
        const result = await device.client.uploadRecords(collection, records, since);
        for (const r of records) oracle.uploaded(d, read(r.id, r.schema, r.payload));
        return result;
      }),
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
    sync: () => profile.sync(),
    async syncStoppedAt(at: Call, nth: number, performed: boolean): Promise<boolean> {
      let stop!: () => void;
      const stopped = new Promise<true>((resolve) => (stop = () => resolve(true)));
      plan = { call: at, left: nth, performed, stop };
      const sync = profile.sync().then(() => false);
      const wasStopped = await Promise.race([sync, stopped]);
      if (wasStopped) profile.restart();
      plan = null;
      return wasStopped;
    },
  };
}

/** Across all runs, so a generator that never reaches the hard cases can't pass. */
const reached = { stopped: 0, deleted: 0, visitAfterDeletion: 0, survived: 0 };

async function run(s: Scenario): Promise<void> {
  let clock = Date.now() - 2 * 24 * 60 * MIN;
  vi.useFakeTimers({ toFake: ['Date'] });
  const tick = () => vi.setSystemTime((clock += TICK));
  tick();

  const first = await signupDevice();
  const accounts = [first, ...(await Promise.all(s.kinds.slice(1).map(() => addDevice(first))))];
  const oracle = new Oracle();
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
      reached.deleted++;
      await p.delete(url);
    } else if (step.k === 'sync') await p.sync();
    else if (await p.syncStoppedAt(step.call, step.nth, step.performed)) reached.stopped++;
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
      const made = oracle.made.get(url)!;
      const surviving = [...made].filter((t) => !oracle.deleted(url, t));
      if (d === 0 && surviving.length > 0) reached.survived++;
      if (d === 0 && surviving.length > 0 && oracle.deletions.some((x) => x.url === url)) reached.visitAfterDeletion++;
      const message = `device ${d}, visits to ${url}`;
      if (p.kind === 'firefox') expect(held.toSorted(), message).toEqual(surviving);
      else {
        // Chrome also holds stand-ins, and can't have others' visits at their times.
        expect(
          held.filter((t) => made.has(t) && oracle.deleted(url, t)),
          message,
        ).toEqual([]);
        expect(held.length > 0, `device ${d} should ${surviving.length ? '' : 'not '}have ${url}`).toBe(
          surviving.length > 0,
        );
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

  it('the cases reached the hard parts', () => {
    // Runs after the two above, in file order.
    if (SEED) return;
    for (const [what, n] of Object.entries(reached)) expect(n, `no case reached: ${what}`).toBeGreaterThan(0);
  });
});
