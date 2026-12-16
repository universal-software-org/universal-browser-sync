// Property tests for send tab: a device sends tabs to another through a network that fails
// before a request arrives, loses only the answer, or answers with a server error; either device
// restarts between calls; queues flush and commands are processed at random. Against the real
// server, once the network is back and both devices have caught up:
// - every tab sent (or queued) is opened on the target exactly once;
// - nothing is opened that wasn't sent;
// - the target's inbox on the server is empty;
// - the sender hears of a tab at most once, and only of one it sent.
//
// UBS_PROPERTY_RUNS sets how many cases run (default 20). A failure prints a seed and path;
// replay it with UBS_PROPERTY_SEED and UBS_PROPERTY_PATH.
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import { ApiError } from '@/api/client';
import type { QueuedCommand } from '@/lib/storage';
import {
  type CommandApi,
  CommandProcessor,
  type OpenTabCommand,
  type ReceiptCommand,
  buildReceipt,
  buildTabCommand,
} from '@/sync/commands';
import { SendQueue, sendOrQueue } from '@/sync/send-queue';

import { type TestDevice, addDevice, memoryItem, signupDevice } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 100);
const SEED = process.env.UBS_PROPERTY_SEED;
const PATH = process.env.UBS_PROPERTY_PATH;

type Fate = 'pass' | 'down' | 'lost' | 'busy';
type Step = { do: 'send' } | { do: 'flush' } | { do: 'process'; who: 'target' | 'sender' } | { do: 'restart' };

/** Each call to `api` meets the next fate: it goes through, never arrives, arrives but its answer is lost, or meets a busy server. */
function unreliable(api: CommandApi, next: () => Fate): CommandApi {
  const through = async <T>(call: () => Promise<T>): Promise<T> => {
    const fate = next();
    if (fate === 'down') throw new TypeError('Failed to fetch');
    if (fate === 'busy') throw new ApiError(503, 'busy', 'try later');
    const result = await call();
    if (fate === 'lost') throw new TypeError('Failed to fetch');
    return result;
  };
  return {
    sendCommand: (target, payload) => through(() => api.sendCommand(target, payload)),
    commands: () => through(() => api.commands()),
    ackCommand: (id) => through(() => api.ackCommand(id)),
  };
}

const sender = (d: TestDevice) => ({ deviceId: d.deviceId, deviceName: 'Phone' });

describe('send tab, property tests', () => {
  it('opens every tab sent exactly once, however the network fails', async () => {
    const steps = fc.array(
      fc.oneof(
        { weight: 4, arbitrary: fc.constant<Step>({ do: 'send' }) },
        { weight: 3, arbitrary: fc.constant<Step>({ do: 'flush' }) },
        {
          weight: 3,
          arbitrary: fc.constantFrom<Step>({ do: 'process', who: 'target' }, { do: 'process', who: 'sender' }),
        },
        { weight: 1, arbitrary: fc.constant<Step>({ do: 'restart' }) },
      ),
      { minLength: 1, maxLength: 14 },
    );
    const fates = fc.array(fc.constantFrom<Fate>('pass', 'pass', 'pass', 'down', 'lost', 'busy'), {
      minLength: 1,
      maxLength: 40,
    });

    // Across all runs, so a generator that never reaches the hard cases can't pass.
    const reached = { sent: 0, queued: 0, refused: 0, redelivered: 0 };
    await fc.assert(
      fc.asyncProperty(steps, fates, async (plan, fateList) => {
        const a = await signupDevice();
        const b = await addDevice(a);
        let calls = 0;
        const next = (): Fate => fateList[calls++ % fateList.length]!;
        let healthy = false;
        const net = (d: TestDevice): CommandApi => (healthy ? d.client : unreliable(d.client, next));

        // What each device keeps between restarts.
        const queueStore = memoryItem<QueuedCommand[]>([]);
        const seenA = memoryItem<string[]>([]);
        const seenB = memoryItem<string[]>([]);
        const opened: string[] = [];
        const heard: string[] = [];
        const sent = new Set<string>();

        // A command the server hands over again: its first delivery was seen, but not acknowledged.
        const handed = new Set<string>();
        const counted = (d: TestDevice): CommandApi => ({
          sendCommand: (target, payload) => net(d).sendCommand(target, payload),
          ackCommand: (id) => net(d).ackCommand(id),
          commands: async () => {
            const list = await net(d).commands();
            for (const c of list) {
              if (handed.has(`${d.deviceId}/${c.id}`)) reached.redelivered++;
              handed.add(`${d.deviceId}/${c.id}`);
            }
            return list;
          },
        });
        const processor = (d: TestDevice, seen: ReturnType<typeof memoryItem<string[]>>) =>
          new CommandProcessor({
            api: counted(d),
            key: d.key,
            deviceId: d.deviceId,
            seen,
            openTab: async (c: OpenTabCommand) => void opened.push(c.id),
            receiveFile: async () => {},
            sendReceipt: async (c, status) => {
              await net(d).sendCommand(
                c.senderDeviceId,
                buildReceipt(d.key, sender(d), c.senderDeviceId, c.id, status),
              );
            },
            onReceipt: async (r: ReceiptCommand) => void heard.push(r.ref),
          });
        let queue = new SendQueue(queueStore);
        let onB = processor(b, seenB);
        let onA = processor(a, seenA);

        const attempt = async (call: () => Promise<unknown>) => {
          try {
            await call();
          } catch {
            // A failed call is reported to the person; what matters is what the devices then hold.
          }
        };

        for (const step of plan) {
          if (step.do === 'send') {
            const tab = buildTabCommand(a.key, sender(a), b.deviceId, {
              url: `https://t.example/${sent.size}`,
              title: 't',
            });
            let outcome: 'sent' | 'queued' | 'refused' = 'refused';
            try {
              outcome = await sendOrQueue(net(a), queue, b.deviceId, tab.payload);
            } catch {
              // The server answered with an error: the person was told, and nothing was queued.
            }
            if (outcome !== 'refused') sent.add(tab.id);
            reached[outcome === 'sent' ? 'sent' : outcome]++;
          } else if (step.do === 'flush') {
            await attempt(() => queue.flush(net(a)));
          } else if (step.do === 'process') {
            await attempt(() => (step.who === 'target' ? onB : onA).process());
          } else {
            queue = new SendQueue(queueStore);
            onB = processor(b, seenB);
            onA = processor(a, seenA);
          }
        }

        // The network comes back; devices catch up.
        healthy = true;
        queue = new SendQueue(queueStore);
        onB = processor(b, seenB);
        onA = processor(a, seenA);
        await queue.flush(a.client);
        await onB.process();
        await onA.process();
        await onB.process();
        await onA.process();

        expect([...opened].sort()).toEqual([...sent].sort());
        expect(await a.client.commands()).toEqual([]);
        expect(await b.client.commands()).toEqual([]);
        expect(new Set(heard).size).toBe(heard.length);
        for (const ref of heard) expect(sent.has(ref)).toBe(true);
      }),
      { numRuns: RUNS, seed: SEED ? Number(SEED) : undefined, path: PATH, endOnFailure: true },
    );
    if (!SEED && !PATH) {
      expect(reached.sent).toBeGreaterThan(0);
      expect(reached.queued).toBeGreaterThan(0);
      expect(reached.refused).toBeGreaterThan(0);
      expect(reached.redelivered).toBeGreaterThan(0);
    }
  }, 600_000);
});
