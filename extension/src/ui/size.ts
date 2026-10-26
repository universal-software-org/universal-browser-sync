const MiB = 1024 * 1024;
const GiB = 1024 * MiB;

/** KiB below a MiB, so a first few bookmarks or tabs don't read as nothing; GiB from one. */
export const formatSize = (bytes: number) =>
  bytes < MiB
    ? `${Math.ceil(bytes / 1024)} KiB`
    : bytes < GiB
      ? `${Number((bytes / MiB).toFixed(1))} MiB`
      : `${Number((bytes / GiB).toFixed(1))} GiB`;

/**
 * The largest file that can be sent now: the account's per-file limit, or the storage left on the
 * server when that is less (files count against it until fetched). `usage` unknown: the limit.
 */
export function fileLimit(
  maxFileBytes: number,
  usage?: { usedBytes: number; quotaBytes: number },
): { bytes: number; byStorage: boolean } {
  const left = usage ? Math.max(0, usage.quotaBytes - usage.usedBytes) : Infinity;
  return left < maxFileBytes ? { bytes: left, byStorage: true } : { bytes: maxFileBytes, byStorage: false };
}
