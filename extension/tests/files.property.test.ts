// Property tests for sending files: a device sends files to another through a network that fails
// before a request arrives, loses only its answer, or answers busy. Sends are cut off and carried
// on, the receiving device restarts, and its commands and files are processed at random. Against
// the real server, once the network is back and every send has been carried on to its end:
// - each file is saved on the target exactly once, with the bytes, name and size it was sent with;
// - nothing else is saved;
// - the server holds none of the blobs, except one whose deletion failed on the way (a blob is
//   deleted on a best-effort basis and expires after an hour otherwise).
//
// UBS_PROPERTY_RUNS sets how many cases run (default 20). A failure prints a seed and path;
// replay it with UBS_PROPERTY_SEED and UBS_PROPERTY_PATH.
import fc from 'fast-check';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { ApiError } from '@/api/client';
import { inboxFile } from '@/lib/file-store';
import type { PendingFile } from '@/lib/storage';
import { FILE_CHUNK_LEN, type FileApi, chunkRetry, dropBlob } from '@/sync/chunk-transfer';
import { CommandProcessor, type FileCommand } from '@/sync/commands';
import { FileReceiver, type UploadState, sendFile } from '@/sync/files';

import { type TestDevice, addDevice, memoryItem, signupDevice } from './helpers';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 20);
const SEED = process.env.UBS_PROPERTY_SEED;
const PATH = process.env.UBS_PROPERTY_PATH;

type Fate = 'pass' | 'down' | 'lost' | 'busy';
type Step = { do: 'send' } | { do: 'carry-on' } | { do: 'receive' } | { do: 'restart' };

/** Sizes: nothing, a few bytes, and a little over a chunk (two chunks). */
const SIZES = [0, 7, 300, FILE_CHUNK_LEN + 5];

function content(index: number, size: number): Uint8Array {
  const out = new Uint8Array(size);
  for (let i = 0; i < size; i++) out[i] = (i * 31 + index * 17 + 5) % 251;
  return out;
}

describe('sending files, property tests', () => {
  const retries = [...chunkRetry.delaysMs];
  beforeAll(() => {
    chunkRetry.delaysMs = [0, 0, 0, 0];
  });
  afterAll(() => {
    chunkRetry.delaysMs = retries;
  });

  it(
    'delivers every file once and leaves nothing on the server, however the network fails',
    async () => {
      const steps = fc.array(
        fc.oneof(
          { weight: 4, arbitrary: fc.constant<Step>({ do: 'send' }) },
          { weight: 3, arbitrary: fc.constant<Step>({ do: 'carry-on' }) },
          { weight: 4, arbitrary: fc.constant<Step>({ do: 'receive' }) },
          { weight: 1, arbitrary: fc.constant<Step>({ do: 'restart' }) },
        ),
        { minLength: 1, maxLength: 12 },
      );
      const sizes = fc.array(fc.constantFrom(...SIZES), { minLength: 12, maxLength: 12 });
      const fates = fc.array(fc.constantFrom<Fate>('pass', 'pass', 'pass', 'pass', 'down', 'lost', 'busy'), {
        minLength: 1,
        maxLength: 60,
      });

      // Across all runs, so a generator that never reaches the hard cases can't pass.
      const reached = { saved: 0, cutOff: 0, resumed: 0 };
      await fc.assert(
        fc.asyncProperty(steps, sizes, fates, async (plan, fileSizes, fateList) => {
          const a = await signupDevice();
          const b = await addDevice(a);
          let calls = 0;
          let healthy = false;
          const blobs = new Set<string>();
          const undeleted = new Set<string>();

          const through = async <T>(
            call: () => Promise<T>,
            onResult?: (r: T) => void,
            onFail?: () => void,
          ): Promise<T> => {
            const fate = healthy ? 'pass' : fateList[calls++ % fateList.length]!;
            const fail = (err: unknown): never => {
              onFail?.();
              throw err;
            };
            if (fate === 'down') return fail(new TypeError('Failed to fetch'));
            if (fate === 'busy') return fail(new ApiError(503, 'busy', 'try later'));
            const result = await call();
            if (fate === 'lost') {
              // The server did it; the device never heard. A blob it never heard of is out of its reach.
              return fail(new TypeError('Failed to fetch'));
            }
            onResult?.(result);
            return result;
          };
          const net = (d: TestDevice): FileApi => ({
            createBlob: (t, size) =>
              through(
                () => d.client.createBlob(t, size),
                (r) => blobs.add(r.id),
              ),
            putBlobChunk: (id, i, sealed) => through(() => d.client.putBlobChunk(id, i, sealed)),
            getBlobChunk: (id, i) => through(() => d.client.getBlobChunk(id, i)),
            deleteBlob: (id) =>
              through(
                () => d.client.deleteBlob(id),
                undefined,
                () => undeleted.add(id),
              ),
            sendCommand: (t, payload) => through(() => d.client.sendCommand(t, payload)),
          });

          // What the receiving device keeps between restarts.
          const pending = memoryItem<PendingFile[]>([]);
          const seen = memoryItem<string[]>([]);
          const saved: { command: FileCommand; data: Uint8Array }[] = [];
          const receiverParts = () => {
            const files = new FileReceiver({
              api: net(b),
              key: b.key,
              deviceId: b.deviceId,
              pending,
              enabled: async () => true,
              save: async (command, chunks) => {
                const file = await inboxFile(command.id, chunks, command.mime);
                saved.push({ command, data: new Uint8Array(await file!.arrayBuffer()) });
              },
              outcome: async () => {},
            });
            const commands = new CommandProcessor({
              api: {
                sendCommand: (t, p) => net(b).sendCommand(t, p),
                commands: () => through(() => b.client.commands()),
                ackCommand: (id) => through(() => b.client.ackCommand(id)),
              },
              key: b.key,
              deviceId: b.deviceId,
              seen,
              openTab: async () => {},
              receiveFile: (_, sealed) => files.add(sealed),
              dropReplayedFile: async (command) => {
                if (!(await files.holds(command.blobId))) await dropBlob(net(b), command.blobId);
              },
              sendReceipt: async () => {},
              onReceipt: async () => {},
            });
            return { files, commands };
          };
          let target = receiverParts();

          // Each file: its bytes, how far its upload got, and whether it was sent.
          const outgoing: { name: string; data: Uint8Array; state?: UploadState; done: boolean }[] = [];
          const attempt = async (file: (typeof outgoing)[number]) => {
            if (file.state) reached.resumed++;
            try {
              await sendFile(
                net(a),
                a.key,
                { deviceId: a.deviceId, deviceName: 'Laptop' },
                b.deviceId,
                {
                  blob: new Blob([file.data as Uint8Array<ArrayBuffer>]),
                  name: file.name,
                  type: 'application/octet-stream',
                },
                { resume: file.state, saveState: async (s) => void (file.state = s) },
              );
              file.done = true;
            } catch {
              // Cut off; it can be carried on from where it got to.
              reached.cutOff++;
            }
          };
          const receive = async () => {
            try {
              await target.commands.process();
              await target.files.process();
            } catch {
              // The network failed; the next try picks up from what was kept.
            }
          };

          for (const step of plan) {
            if (step.do === 'send') {
              const n = outgoing.length;
              const file = { name: `file-${n}.bin`, data: content(n, fileSizes[n % fileSizes.length]!), done: false };
              outgoing.push(file);
              await attempt(file);
            } else if (step.do === 'carry-on') {
              const file = outgoing.find((f) => !f.done);
              if (file) await attempt(file);
            } else if (step.do === 'receive') {
              await receive();
            } else {
              target = receiverParts();
            }
          }

          healthy = true;
          for (const file of outgoing) if (!file.done) await attempt(file);
          expect(outgoing.every((f) => f.done)).toBe(true);
          target = receiverParts();
          await receive();
          await receive();

          reached.saved += saved.length;
          expect(saved.map((s) => s.command.name).sort()).toEqual(outgoing.map((f) => f.name).sort());
          for (const { command, data } of saved) {
            const sent = outgoing.find((f) => f.name === command.name)!;
            expect(command.size).toBe(sent.data.length);
            expect(data).toEqual(sent.data);
          }
          for (const id of blobs) {
            if (undeleted.has(id)) continue;
            const left = await b.client.getBlobChunk(id, 0).then(
              () => true,
              () => false,
            );
            expect(left).toBe(false);
          }
        }),
        { numRuns: RUNS, seed: SEED ? Number(SEED) : undefined, path: PATH, endOnFailure: true },
      );
      if (!SEED && !PATH) {
        expect(reached.saved).toBeGreaterThan(0);
        expect(reached.cutOff).toBeGreaterThan(0);
        expect(reached.resumed).toBeGreaterThan(0);
      }
    },
    Math.max(900_000, RUNS * 3000),
  );
});
