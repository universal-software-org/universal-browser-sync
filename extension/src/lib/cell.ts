// Cells: servers that each hold some of the accounts, behind a router that sends every request to
// the right one (see `ubs_proto::cell`). A device token is `<cell>.<secret>` and a pairing channel ID
// starts with the cell's number in two base32 characters, so the router needs no lookup. Only the
// secret is hashed, so an account that moves keeps its tokens with a new cell in front.
//
// This mirrors `crates/ubs-proto/src/cell.rs`: the constants are generated from it (cell.generated.ts) and both run the cases in
// `docs/cell-vectors.json`.

import { CELL_BASE32 as BASE32, CELL_MAX as MAX } from './cell.generated';

/** `c1` to `c1023`, with no leading zeros. */
export function isCell(cell: string): boolean {
  if (!/^c[1-9][0-9]{0,3}$/.test(cell)) return false;
  return Number(cell.slice(1)) <= MAX;
}

/** Splits a device token into its cell and secret; `null` if it has no cell. */
export function splitToken(token: string): { cell: string; secret: string } | null {
  const dot = token.indexOf('.');
  if (dot < 0) return null;
  const cell = token.slice(0, dot);
  const secret = token.slice(dot + 1);
  return isCell(cell) && secret ? { cell, secret } : null;
}

export function joinToken(cell: string, secret: string): string {
  return `${cell}.${secret}`;
}

/** The cell that opened a pairing channel, from its ID. */
export function channelCell(channelId: string): string | null {
  if (channelId.length < 3) return null;
  const hi = BASE32.indexOf(channelId[0]!);
  const lo = BASE32.indexOf(channelId[1]!);
  if (hi < 0 || lo < 0) return null;
  const n = (hi << 5) | lo;
  return n >= 1 ? `c${n}` : null;
}
