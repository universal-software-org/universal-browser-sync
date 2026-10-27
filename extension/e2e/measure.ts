// Measurements the large-file tests report.
import { createHash } from 'node:crypto';
import { createReadStream, readdirSync, readFileSync } from 'node:fs';

/** Total resident memory (MiB) of this process's descendants whose command line matches `name`. */
export function residentMiB(name: RegExp): number {
  const children = new Map<number, number[]>();
  for (const entry of readdirSync('/proc')) {
    const pid = Number(entry);
    if (!pid) continue;
    try {
      const ppid = Number(/^PPid:\s+(\d+)/m.exec(readFileSync(`/proc/${pid}/status`, 'utf8'))![1]);
      children.set(ppid, [...(children.get(ppid) ?? []), pid]);
    } catch {
      // Exited while listing.
    }
  }
  let kib = 0;
  const visit = (pid: number) => {
    for (const child of children.get(pid) ?? []) {
      try {
        if (name.test(readFileSync(`/proc/${child}/cmdline`, 'utf8'))) {
          kib += Number(/^VmRSS:\s+(\d+)/m.exec(readFileSync(`/proc/${child}/status`, 'utf8'))?.[1] ?? 0);
        }
      } catch {
        // Exited while reading.
      }
      visit(child);
    }
  };
  visit(process.pid);
  return Math.round(kib / 1024);
}

/** Samples `residentMiB(name)` until stopped; returns the peak. */
export function peakMemory(name: RegExp): { stop(): number } {
  let peak = residentMiB(name);
  const timer = setInterval(() => (peak = Math.max(peak, residentMiB(name))), 500);
  return {
    stop() {
      clearInterval(timer);
      return Math.max(peak, residentMiB(name));
    },
  };
}

export async function sha256(file: string): Promise<string> {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(file)) hash.update(chunk as Buffer);
  return hash.digest('hex');
}
