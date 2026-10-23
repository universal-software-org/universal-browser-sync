// `major.minor.patch` version strings, as used by the extension and the server's /v1/info.

export type Version = [number, number, number];

/** Ignores any `-pre` or `+build` suffix. */
export function parseVersion(text: string): Version | null {
  const match = /^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$/.exec(text.trim());
  return match ? [Number(match[1]), Number(match[2]), Number(match[3])] : null;
}

/** Negative if `a` is older than `b`, positive if newer, 0 if equal. */
export function compareVersions(a: Version, b: Version): number {
  for (let i = 0; i < 3; i++) {
    const diff = a[i]! - b[i]!;
    if (diff !== 0) return diff;
  }
  return 0;
}
