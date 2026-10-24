import { useEffect, useState } from 'preact/hooks';

const TICK_MS = 30_000;

// One clock for the page, moved on every 30 seconds while the page is visible.
let current = Date.now();
const listeners = new Set<(now: number) => void>();
let timer: ReturnType<typeof setInterval> | undefined;
function tick(): void {
  current = Date.now();
  listeners.forEach((l) => l(current));
}
function schedule(): void {
  clearInterval(timer);
  timer = undefined;
  if (document.visibilityState !== 'visible' || listeners.size === 0) return;
  tick();
  timer = setInterval(tick, TICK_MS);
}
document.addEventListener('visibilitychange', schedule);

/** The current time, redrawing the component as it moves on, so "2 min ago" stays right. */
export function useNow(): number {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    listeners.add(setNow);
    if (listeners.size === 1) schedule();
    return () => {
      listeners.delete(setNow);
      if (listeners.size === 0) schedule();
    };
  }, []);
  return now;
}

export function timeAgo(ms: number, now: number): string {
  const s = Math.round((now - ms) / 1000);
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} d ago`;
}
