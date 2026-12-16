// Property tests for the share history: any run of sends, receipts (late, repeated, from the wrong
// device) and restarts. A receipt never moves an entry back or changes one that isn't addressed to
// it; the list stays within its limits except for entries still live; files waiting to be saved
// are never lost to a restart, and never listed twice.
//
// UBS_PROPERTY_RUNS sets how many cases run (default 1000).
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import type { ShareEntry } from '@/lib/page-state';
import { isActive, isAtLeast } from '@/lib/share-status';
import type { ReceiptStatus } from '@/sync/commands';
import { HISTORY_MAX_ITEMS, ShareHistory } from '@/sync/share-history';

import { memoryItem } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 1000);
const SEED = process.env.UBS_PROPERTY_SEED;
const DAY = 24 * 3600 * 1000;

type Step =
  | { do: 'sendTab'; id: number }
  | { do: 'sendFile'; id: number }
  | { do: 'receiveFile'; id: number }
  | { do: 'receipt'; id: number; from: 'phone' | 'other'; status: ReceiptStatus }
  | { do: 'flood'; from: number }
  | { do: 'wait'; days: number }
  | { do: 'restart' };

// Mostly few, so receipts meet the same entries; sometimes many, to pass the list limit.
const id = fc.oneof({ arbitrary: fc.nat({ max: 5 }), weight: 4 }, { arbitrary: fc.nat({ max: 150 }), weight: 1 });
const step: fc.Arbitrary<Step> = fc.oneof(
  fc.record({ do: fc.constant('sendTab' as const), id }),
  fc.record({ do: fc.constant('sendFile' as const), id }),
  fc.record({ do: fc.constant('receiveFile' as const), id }),
  {
    arbitrary: fc.record({
      do: fc.constant('receipt' as const),
      id,
      from: fc.constantFrom('phone' as const, 'other' as const),
      status: fc.constantFrom<ReceiptStatus>('opened', 'received', 'saved', 'refused', 'failed'),
    }),
    weight: 4,
  },
  // Many entries at once, so the list limit is reached.
  fc.record({ do: fc.constant('flood' as const), from: fc.nat({ max: 150 }) }),
  fc.record({ do: fc.constant('wait' as const), days: fc.nat({ max: 20 }) }),
  fc.constant({ do: 'restart' as const }),
);

describe('share history, property tests', () => {
  it('only moves entries on, keeps its limits, and loses no file waiting to be saved', async () => {
    // Across all runs, so a generator that never reaches the hard cases can't pass.
    const reached = { advanced: 0, ignored: 0, restoredFiles: 0, trimmed: 0 };
    await fc.assert(
      fc.asyncProperty(fc.array(step, { maxLength: 400 }), async (plan) => {
        const clock = { t: 10_000 * DAY };
        let store = memoryItem<ShareEntry[]>([]);
        const waiting = memoryItem<ShareEntry[]>([]);
        let h = new ShareHistory(store, waiting, () => clock.t);
        const entry = (n: number, p: Partial<ShareEntry>): Omit<ShareEntry, 'changed'> => ({
          id: `e${n}`,
          commandId: `c${n}`,
          direction: 'sent',
          kind: 'tab',
          title: `t${n}`,
          url: 'https://a.example/',
          deviceId: 'phone',
          deviceName: 'Phone',
          at: clock.t,
          status: 'sent',
          ...p,
        });

        for (const s of plan) {
          clock.t += 1000;
          if (s.do === 'sendTab') await h.add(entry(s.id, {}));
          else if (s.do === 'sendFile') await h.add(entry(s.id, { kind: 'file', status: 'sending' }));
          else if (s.do === 'receiveFile')
            await h.add(entry(s.id, { direction: 'received', kind: 'file', status: 'received', chunks: 1 }));
          else if (s.do === 'flood') for (let k = 0; k < HISTORY_MAX_ITEMS + 5; k++) await h.add(entry(s.from + k, {}));
          else if (s.do === 'receipt') {
            const before = await h.list();
            await h.applyReceipt(`c${s.id}`, s.from, s.status);
            const after = await h.list();
            // A receipt for an entry that is there, which still changes nothing: wrong device or
            // not a step forward.
            const addressed = before.filter((e) => e.commandId === `c${s.id}`);
            if (
              addressed.length > 0 &&
              !after.some((e) => addressed.some((b) => b.id === e.id && b.status !== e.status))
            )
              reached.ignored++;
            for (const e of after) {
              const was = before.find((b) => b.id === e.id);
              if (!was) continue;
              expect(isAtLeast(e.status, was.status)).toBe(true);
              // Only the entry it was addressed to, from the device it went to, changes.
              if (e.status !== was.status) {
                reached.advanced++;
                expect(was.direction).toBe('sent');
                expect(was.commandId).toBe(`c${s.id}`);
                expect(was.deviceId).toBe(s.from);
              }
            }
          } else if (s.do === 'wait') clock.t += s.days * DAY;
          else {
            // The browser closed: the list is gone, what waits to be saved is on disk.
            const kept = (await h.list()).filter((e) => e.chunks !== undefined).map((e) => e.id);
            store = memoryItem<ShareEntry[]>([]);
            h = new ShareHistory(store, waiting, () => clock.t);
            await h.restore();
            reached.restoredFiles += kept.length;
            expect(
              (await h.list())
                .filter((e) => e.chunks !== undefined)
                .map((e) => e.id)
                .sort(),
            ).toEqual(kept.sort());
          }
          const list = await h.list();
          expect(new Set(list.map((e) => e.id)).size).toBe(list.length);
          if (list.filter((e) => !isActive(e)).length >= HISTORY_MAX_ITEMS) reached.trimmed++;
          expect(list.filter((e) => !isActive(e)).length).toBeLessThanOrEqual(HISTORY_MAX_ITEMS);
          // What waits on disk is exactly the received files still in the list.
          expect((await waiting.getValue()).map((e) => e.id).sort()).toEqual(
            list
              .filter((e) => e.chunks !== undefined)
              .map((e) => e.id)
              .sort(),
          );
        }
      }),
      { numRuns: RUNS, seed: SEED ? Number(SEED) : undefined },
    );
    if (!SEED) {
      expect(reached.advanced).toBeGreaterThan(0);
      expect(reached.ignored).toBeGreaterThan(0);
      expect(reached.restoredFiles).toBeGreaterThan(0);
      expect(reached.trimmed).toBeGreaterThan(0);
    }
  }, 300_000);
});
