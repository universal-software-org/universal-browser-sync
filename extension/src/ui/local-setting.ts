// A page's small per-viewer conveniences (the popup's tab, folded lists) in localStorage. It can throw or come back empty (private windows,
// blocked site data), and nothing here depends on it, so a failure is a setting that is not remembered.

export function readLocal(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

export function writeLocal(key: string, value: string): void {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Not remembered.
  }
}
