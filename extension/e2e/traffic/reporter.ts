// Prints the traffic measurements of this run as one table.
import type { Reporter, TestCase, TestResult } from '@playwright/test/reporter';

import type { Summary } from './proxy';

interface Measurement {
  browser: string;
  phase: string;
  tabs: number;
  notes: Record<string, number | string>;
  summary: Summary;
}

const kib = (n: number) => (n / 1024).toFixed(1);

export default class TrafficReporter implements Reporter {
  private readonly rows = new Map<string, Measurement | string>();

  onTestEnd(test: TestCase, result: TestResult): void {
    const body = result.attachments.find((a) => a.name === 'traffic')?.body;
    this.rows.set(
      test.title,
      body ? (JSON.parse(body.toString()) as Measurement) : `did not measure (${result.status})`,
    );
  }

  onEnd(): void {
    if (this.rows.size === 0) return;
    const table: Array<Record<string, string | number>> = [];
    const details: string[] = [];
    for (const [title, row] of [...this.rows].sort(([a], [b]) => a.localeCompare(b))) {
      if (typeof row === 'string') {
        details.push(`${title}: ${row}`);
        continue;
      }
      const s = row.summary;
      const name = row.phase === 'browse' ? `${title} (tabs: ${row.tabs})` : title;
      table.push({
        run: name,
        secs: s.seconds,
        requests: s.requests,
        conns: s.connections,
        'ws opens': s.wsOpened,
        'ws up': `${Math.round(s.wsUpFraction * 100)}%`,
        'KiB up': kib(s.bytesUp),
        'KiB down': kib(s.bytesDown),
        keepalives: s.keepaliveFrames,
        notes: Object.entries(row.notes)
          .map(([k, v]) => `${k} ${v}`)
          .join(', '),
      });
      const by = Object.entries(s.byRequest).map(
        ([key, r]) => `  ${r.count}× ${key} (${kib(r.up)} up, ${kib(r.down)} down)`,
      );
      details.push(`${name}:`, ...(by.length ? by : ['  no requests']));
    }
    console.table(table);
    console.log(details.join('\n'));
  }
}
