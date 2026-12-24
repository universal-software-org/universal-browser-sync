import { useCallback, useEffect, useRef, useState } from 'preact/hooks';

export const errorMessage = (err: unknown) => (err instanceof Error ? err.message : String(err));

export interface Async<T> {
  /** The last value loaded; kept while a reload runs or fails. */
  value?: T;
  error: string;
  loading: boolean;
  reload: () => void;
}

/**
 * The text fields of a form as one state object: `values` to read, and `field(name)` for the `value`
 * and `onInput` props of an `<input>`.
 */
export function useFields<T extends Record<string, string>>(initial: T) {
  const [values, setValues] = useState(initial);
  const field = (name: keyof T) => ({
    value: values[name],
    onInput: (e: Event) => {
      const value = (e.currentTarget as HTMLInputElement).value;
      setValues((v) => ({ ...v, [name]: value }));
    },
  });
  return { values, field };
}

/** Runs `fn` on mount, again when `deps` change, and on `reload()`. A stale reply is dropped. */
export function useAsync<T>(fn: () => Promise<T>, deps: unknown[] = []): Async<T> {
  const [state, setState] = useState<{ value?: T; error: string; loading: boolean }>({ error: '', loading: true });
  const [run, setRun] = useState(0);
  useEffect(() => {
    let live = true;
    setState((s) => ({ ...s, loading: true }));
    fn().then(
      (value) => live && setState({ value, error: '', loading: false }),
      (err: unknown) => live && setState((s) => ({ value: s.value, error: errorMessage(err), loading: false })),
    );
    return () => {
      live = false;
    };
  }, [...deps, run]);
  const reload = useCallback(() => setRun((n) => n + 1), []);
  return { ...state, reload };
}

/** A form's busy flag and error: `run(fn)` sets busy while `fn` runs and shows what it throws. */
export function useBusy() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const run = useCallback(async (fn: () => Promise<void>) => {
    setBusy(true);
    setError('');
    try {
      await fn();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  }, []);
  return { busy, error, setError, run };
}

/**
 * Calls `fn` now and then every `ms` while `enabled`, each call after the last one finished. `fn`
 * gets `active()`, false once the poll stopped, to drop a reply that arrives after that.
 */
export function usePoll(fn: (active: () => boolean) => Promise<void> | void, ms: number, enabled = true): void {
  const latest = useRef(fn);
  latest.current = fn;
  useEffect(() => {
    if (!enabled) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const active = () => !stopped;
    const tick = async () => {
      await latest.current(active);
      if (!stopped) timer = setTimeout(() => void tick(), ms);
    };
    void tick();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [enabled, ms]);
}

interface Watchable<T> {
  getValue(): Promise<T>;
  watch(cb: (value: T) => void): () => void;
}

/**
 * A stored item's value, kept up to date as the background changes it. `initial` is shown until
 * the first read; `undefined` until then without one.
 */
export function useStorageItem<T>(item: Watchable<T>, initial?: T): T | undefined {
  const [value, setValue] = useState<T | undefined>(initial);
  useEffect(() => {
    let changed = false;
    let live = true;
    void item.getValue().then((v) => {
      // A change seen meanwhile is newer than this read.
      if (live && !changed) setValue(() => v);
    });
    const unwatch = item.watch((v) => {
      changed = true;
      setValue(() => v);
    });
    return () => {
      live = false;
      unwatch();
    };
  }, [item]);
  return value;
}

/** `value` as it was when the page was last looked at, for what costs a request to follow. */
export function useWhileVisible<T>(value: T): T {
  const [visible, setVisible] = useState(() => document.visibilityState === 'visible');
  const shown = useRef(value);
  useEffect(() => {
    const update = () => setVisible(document.visibilityState === 'visible');
    document.addEventListener('visibilitychange', update);
    return () => document.removeEventListener('visibilitychange', update);
  }, []);
  if (visible) shown.current = value;
  return shown.current;
}
