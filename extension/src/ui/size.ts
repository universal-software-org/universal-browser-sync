const MiB = 1024 * 1024;
const GiB = 1024 * MiB;

/** KiB below a MiB, so a first few bookmarks or tabs don't read as nothing; GiB from one. */
export const formatSize = (bytes: number) =>
  bytes < MiB
    ? `${Math.ceil(bytes / 1024)} KiB`
    : bytes < GiB
      ? `${Number((bytes / MiB).toFixed(1))} MiB`
      : `${Number((bytes / GiB).toFixed(1))} GiB`;
