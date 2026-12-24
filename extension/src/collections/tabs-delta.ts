// What changed in a device's open tabs since its last upload, so that opening one tab doesn't send
// a hundred again.
import type { TabEntry } from './tabs';

/** `[first, count]`: tabs taken over from the windows before, counted through all of them in order. */
type Run = [first: number, count: number];

export interface TabsDelta {
  /** The full snapshot this belongs to; its record's ID says how many changes came before it. */
  base: string;
  updated: number;
  windows: Array<Array<TabEntry | Run>>;
}

/** More tabs than any snapshot holds. */
const MAX_TABS = 20_000;

/** Equal for equal tabs. Not simply their JSON: Chrome's storage gives objects back with their keys in another order. */
function textOf(t: TabEntry): string {
  return JSON.stringify([t.url, t.title, t.favIconUrl, t.pinned]);
}

/** `after`, with runs in place of the tabs `before` has. */
export function diffWindows(before: TabEntry[][], after: TabEntry[][]): TabsDelta['windows'] {
  const old = before.flat().map(textOf);
  const first = new Map<string, number>();
  old.forEach((t, i) => first.has(t) || first.set(t, i));
  return after.map((tabs) => {
    const out: Array<TabEntry | Run> = [];
    let run: Run | undefined;
    for (const tab of tabs) {
      const text = textOf(tab);
      if (run && old[run[0] + run[1]] === text) {
        run[1] += 1;
        continue;
      }
      const at = first.get(text);
      run = at === undefined ? undefined : [at, 1];
      out.push(run ?? tab);
    }
    return out;
  });
}

/** The windows `delta` describes, or null if it doesn't fit `before`. Its tabs are as unchecked as they came. */
export function applyDelta(before: unknown[][], delta: TabsDelta): unknown[][] | null {
  const old = before.flat();
  const windows: unknown[][] = [];
  let total = 0;
  for (const items of delta.windows) {
    if (!Array.isArray(items)) return null;
    const tabs: unknown[] = [];
    for (const item of items) {
      if (!Array.isArray(item)) tabs.push(item);
      else {
        const [at, count] = item;
        if (!Number.isInteger(at) || !Number.isInteger(count) || at < 0 || count < 1 || at + count > old.length) {
          return null;
        }
        if (total + tabs.length + count > MAX_TABS) return null;
        tabs.push(...old.slice(at, at + count));
      }
    }
    total += tabs.length;
    windows.push(tabs);
  }
  return windows;
}

export function parseDelta(data: unknown): TabsDelta | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Record<string, unknown>;
  if (typeof d.base !== 'string' || !Number.isFinite(d.updated)) return null;
  if (!Array.isArray(d.windows)) return null;
  return { base: d.base, updated: d.updated as number, windows: d.windows };
}
