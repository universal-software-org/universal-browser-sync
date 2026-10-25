/**
 * Wraps `run` so calls take turns: a call while a run is in progress waits for
 * it and gets one more run after, however many calls came meanwhile. For work
 * that fetches whatever is waiting, where a trigger during a run may mean
 * something new arrived.
 */
export function coalesce(run: () => Promise<void>): () => Promise<void> {
  let current: Promise<void> | undefined;
  let again = false;
  return () => {
    if (current) {
      again = true;
      return current;
    }
    current = (async () => {
      try {
        do {
          again = false;
          await run();
        } while (again);
      } finally {
        current = undefined;
      }
    })();
    return current;
  };
}
