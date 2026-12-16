// Property tests for bookmark sync: random devices make random edits, sync in random order and are
// stopped partway through syncs, against the real server. Once every device has synced to rest:
// - all devices hold the same bookmarks, in the same order;
// - another round changes nothing;
// - no bookmark is on a device twice, including one several devices had before they joined;
// - a bookmark that a device deleted and no device changed is gone from every device;
// - every bookmark that no device deleted is still on every device (a device that starts reading
//   from the beginning again included).
//
// UBS_PROPERTY_RUNS sets how many cases run (default 100). A failure prints a seed and path;
// replay it with UBS_PROPERTY_SEED and UBS_PROPERTY_PATH.
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import type { BookmarkNode, Flavor } from '@/collections/bookmarks';

import { type Profile, browserProfile } from './bookmark-profile';
import { addDevice, signupDevice } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 100);
const SEED = process.env.UBS_PROPERTY_SEED;
const PATH = process.env.UBS_PROPERTY_PATH;

const ROOTS = ['toolbar', 'other', 'mobile'] as const;
type Root = (typeof ROOTS)[number];
// Few titles, so that folders of the same name meet in a first sync.
const TITLES = ['A', 'B', 'C'];

// Targets are picked by index into what the device has at that moment, modulo its size, so a
// shrunk case still runs.
type Edit =
  | { k: 'add'; parent: number; title: string }
  | { k: 'folder'; parent: number; title: string }
  | { k: 'separator'; parent: number }
  | { k: 'rename'; target: number; title: string }
  | { k: 'move'; target: number; parent: number; index: number }
  | { k: 'remove'; target: number };
type Step = { d: number } & (Edit | { k: 'sync' } | { k: 'stopped'; after: number } | { k: 'reread' });

const title = fc.constantFrom(...TITLES);
const edit: fc.Arbitrary<Edit> = fc.oneof(
  { arbitrary: fc.record({ k: fc.constant('add' as const), parent: fc.nat(), title }), weight: 3 },
  { arbitrary: fc.record({ k: fc.constant('folder' as const), parent: fc.nat(), title }), weight: 2 },
  { arbitrary: fc.record({ k: fc.constant('separator' as const), parent: fc.nat() }), weight: 1 },
  { arbitrary: fc.record({ k: fc.constant('rename' as const), target: fc.nat(), title }), weight: 1 },
  {
    arbitrary: fc.record({ k: fc.constant('move' as const), target: fc.nat(), parent: fc.nat(), index: fc.nat() }),
    weight: 2,
  },
  { arbitrary: fc.record({ k: fc.constant('remove' as const), target: fc.nat() }), weight: 1 },
);

function scenario(devices: number) {
  const d = fc.nat({ max: devices - 1 });
  const step: fc.Arbitrary<Step> = fc.oneof(
    { arbitrary: fc.tuple(d, edit).map(([d, e]) => ({ d, ...e })), weight: 3 },
    { arbitrary: d.map((d) => ({ d, k: 'sync' as const })), weight: 3 },
    { arbitrary: fc.record({ d, k: fc.constant('stopped' as const), after: fc.nat({ max: 8 }) }), weight: 1 },
    // The device's next pull starts from the beginning, as after the server purged old records.
    { arbitrary: d.map((d) => ({ d, k: 'reread' as const })), weight: 1 },
  );
  return fc.record({
    flavors: fc.array(fc.constantFrom<Flavor>('chrome', 'firefox'), { minLength: devices, maxLength: devices }),
    batchSizes: fc.array(fc.option(fc.integer({ min: 1, max: 4 }), { nil: undefined }), {
      minLength: devices,
      maxLength: devices,
    }),
    // Bookmarks that some devices already have before they first sync, each device's copy in its
    // own place and under its own title.
    shared: fc.array(
      fc.uniqueArray(fc.record({ d, root: fc.constantFrom(...ROOTS), title }), {
        minLength: 2,
        maxLength: devices,
        selector: (h) => h.d,
      }),
      { maxLength: 3 },
    ),
    // Each device's own bookmarks before it first syncs.
    initial: fc.array(fc.array(edit, { maxLength: 4 }), { minLength: devices, maxLength: devices }),
    steps: fc.array(step, { maxLength: 30 }),
  });
}
type Scenario = typeof scenario extends (n: number) => fc.Arbitrary<infer S> ? S : never;

/** What the test knows about each bookmark, by its URL (unique per bookmark created). */
class Ledger {
  private next = 0;
  readonly created = new Set<string>();
  readonly deleted = new Set<string>();
  /** Shared bookmarks that some device edited: where they end up is the merge's call. */
  readonly touched = new Set<string>();
  readonly shared = new Set<string>();
  /** Bookmarks that a rename or a move gave another reason to stay than not being deleted. */
  readonly edited = new Set<string>();

  url(): string {
    const url = `https://b${this.next++}.example/`;
    this.created.add(url);
    return url;
  }
}

function walk(node: BookmarkNode, visit: (n: BookmarkNode) => void): void {
  visit(node);
  for (const c of node.children ?? []) walk(c, visit);
}

async function syncedItems(p: Profile): Promise<{ folders: BookmarkNode[]; items: BookmarkNode[] }> {
  const folders: BookmarkNode[] = [];
  const items: BookmarkNode[] = [];
  for (const root of ROOTS) {
    const id = p.bookmarks.root(root);
    const node = p.bookmarks.find((n) => n.id === id)!;
    folders.push(node);
    for (const c of node.children ?? [])
      walk(c, (n) => {
        items.push(n);
        if (n.url === undefined && n.type !== 'separator') folders.push(n);
      });
  }
  return { folders, items };
}

function urlsUnder(node: BookmarkNode): string[] {
  const urls: string[] = [];
  walk(node, (n) => n.url !== undefined && urls.push(n.url));
  return urls;
}

async function applyEdit(p: Profile, e: Edit, ledger: Ledger): Promise<void> {
  const { folders, items } = await syncedItems(p);
  const pick = <T>(list: T[], i: number): T | undefined => (list.length ? list[i % list.length] : undefined);
  switch (e.k) {
    case 'add':
      await p.bookmarks.create({ parentId: pick(folders, e.parent)!.id, title: e.title, url: ledger.url() });
      return;
    case 'folder':
      await p.bookmarks.create({ parentId: pick(folders, e.parent)!.id, title: e.title });
      return;
    case 'separator':
      // Chrome has none.
      if (p.bookmarks.flavor === 'firefox') {
        await p.bookmarks.create({ parentId: pick(folders, e.parent)!.id, type: 'separator' });
      }
      return;
    case 'rename': {
      const target = pick(
        items.filter((n) => n.type !== 'separator'),
        e.target,
      );
      if (!target) return;
      for (const url of urlsUnder(target)) {
        ledger.touched.add(url);
        ledger.edited.add(url);
      }
      await p.bookmarks.update(target.id, { title: e.title });
      return;
    }
    case 'move': {
      const target = pick(items, e.target);
      if (!target) return;
      const inside = new Set<string>();
      walk(target, (n) => inside.add(n.id));
      const parent = pick(
        folders.filter((f) => !inside.has(f.id)),
        e.parent,
      )!;
      for (const url of urlsUnder(target)) {
        ledger.touched.add(url);
        ledger.edited.add(url);
      }
      await p.bookmarks.move(target.id, { parentId: parent.id, index: e.index % ((parent.children?.length ?? 0) + 1) });
      return;
    }
    case 'remove': {
      const target = pick(items, e.target);
      if (!target) return;
      for (const url of urlsUnder(target)) {
        ledger.deleted.add(url);
        ledger.touched.add(url);
      }
      await p.bookmarks.removeTree(target.id);
      return;
    }
  }
}

/** A root's contents as all browsers can hold them: Chrome has no separators. */
function portable(shape: unknown[]): unknown[] {
  return shape
    .filter((x) => x !== '---')
    .map((x) =>
      typeof x === 'string' ? x : Object.fromEntries(Object.entries(x as object).map(([k, v]) => [k, portable(v)])),
    );
}

/** Across all runs, so a generator that never reaches the hard cases can't pass. */
const reached = { stopped: 0, rereadAfterRemoval: 0, removed: 0, moved: 0, sharedMatched: 0, kept: 0 };

async function run(s: Scenario): Promise<void> {
  const first = await signupDevice();
  const accounts = [first, ...(await Promise.all(s.flavors.slice(1).map(() => addDevice(first))))];
  const profiles = accounts.map((a, i) => browserProfile(a, s.flavors[i]!, `p${i}`, a.client, s.batchSizes[i]));
  const ledger = new Ledger();

  for (const holders of s.shared) {
    const url = ledger.url();
    ledger.shared.add(url);
    for (const { d, root, title } of holders)
      await profiles[d]!.bookmarks.create({ parentId: profiles[d]!.bookmarks.root(root), title, url });
  }
  for (const [d, edits] of s.initial.entries()) for (const e of edits) await applyEdit(profiles[d]!, e, ledger);

  for (const step of s.steps) {
    const p = profiles[step.d]!;
    if (step.k === 'sync') await p.sync();
    else if (step.k === 'reread') {
      if (ledger.deleted.size > 0) reached.rereadAfterRemoval++;
      p.rereadAll();
    } else if (step.k === 'stopped') {
      p.stopAfter(step.after);
      let stopped = false;
      await p.sync().catch(() => void (stopped = true));
      if (stopped) reached.stopped++;
      p.stopAfter(Number.POSITIVE_INFINITY);
    } else {
      if (step.k === 'remove' || step.k === 'move') {
        const before = ledger.deleted.size + ledger.touched.size;
        await applyEdit(p, step, ledger);
        if (ledger.deleted.size + ledger.touched.size > before) reached[step.k === 'remove' ? 'removed' : 'moved']++;
      } else await applyEdit(p, step, ledger);
    }
  }

  // Sync round after round until one changes nothing.
  let rounds = 0;
  for (let quiet = false; !quiet; rounds++) {
    if (rounds >= profiles.length + 3) throw new Error(`still syncing changes after ${rounds} rounds`);
    quiet = true;
    for (const p of profiles) {
      const r = await p.sync();
      if (r.uploaded || r.downloaded) quiet = false;
    }
  }

  const describeRoots = (p: Profile, keep: (shape: unknown[]) => unknown[]) =>
    Object.fromEntries(ROOTS.map((r: Root) => [r, keep(p.bookmarks.shape(p.bookmarks.root(r)))]));
  const reference = describeRoots(profiles[0]!, portable);
  for (const p of profiles.slice(1)) expect(describeRoots(p, portable)).toEqual(reference);
  const firefox = profiles.filter((p) => p.bookmarks.flavor === 'firefox');
  for (const p of firefox.slice(1)) expect(describeRoots(p, (x) => x)).toEqual(describeRoots(firefox[0]!, (x) => x));

  for (const url of ledger.shared) if (!ledger.touched.has(url)) reached.sharedMatched++;
  for (const url of ledger.created) if (!ledger.deleted.has(url)) reached.kept++;

  for (const [i, p] of profiles.entries()) {
    const counts = new Map<string, number>();
    const [top] = await p.bookmarks.getTree();
    walk(top!, (n) => n.url !== undefined && counts.set(n.url, (counts.get(n.url) ?? 0) + 1));
    for (const [url, n] of counts) {
      // A shared bookmark one device edited before joining may stay apart from the others' copy.
      if (ledger.shared.has(url) && ledger.touched.has(url)) continue;
      expect(n, `device ${i} holds ${url} ${n} times`).toBe(1);
    }
    // A deletion stands unless someone else changed the bookmark meanwhile.
    for (const url of ledger.deleted) {
      if (ledger.edited.has(url) || ledger.shared.has(url)) continue;
      expect(counts.has(url), `device ${i} holds ${url}, which was deleted`).toBe(false);
    }
    for (const url of ledger.created) {
      if (ledger.deleted.has(url)) continue;
      expect(counts.has(url), `device ${i} lost ${url}, which no device deleted`).toBe(true);
    }
  }
}

describe('bookmark sync, random edits and interleavings', () => {
  it.each([2, 3])(
    '%i devices converge without losing or duplicating bookmarks',
    async (devices) => {
      await fc.assert(
        fc.asyncProperty(scenario(devices), run),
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
