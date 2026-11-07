// Cells: servers that each hold some of the accounts, behind a router that sends every request to
// the right one (see `ubs_proto::cell`). A device token is `<cell>.<secret>` and a pairing channel ID
// starts with the cell's number in two base32 characters, so the router needs no lookup. Only the
// secret is hashed, so an account that moves keeps its tokens with a new cell in front.
//
// The rules are `ubs_proto::cell`'s, compiled into ubs-wasm: these need the module loaded
// (`initCrypto`), which everything that handles a token or an error from the server does first.
import {
  channelCell as wasmChannelCell,
  isCell as wasmIsCell,
  joinToken as wasmJoinToken,
  splitToken as wasmSplitToken,
} from '@/crypto';

/** `c1` to `c1023`, with no leading zeros. */
export const isCell = (cell: string): boolean => wasmIsCell(cell);

/** Splits a device token into its cell and secret; `null` if it has no cell. */
export function splitToken(token: string): { cell: string; secret: string } | null {
  const parts = wasmSplitToken(token);
  return parts ? { cell: parts[0]!, secret: parts[1]! } : null;
}

export const joinToken = (cell: string, secret: string): string => wasmJoinToken(cell, secret);

/** The cell that opened a pairing channel, from its ID. */
export const channelCell = (channelId: string): string | null => wasmChannelCell(channelId) ?? null;
