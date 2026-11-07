// What a pairing QR code holds: a link to the server's `/pair` help page with the code in the
// fragment, like Firefox's `firefox.com/pair#…`. The fragment never reaches a server, and the
// new device learns the server from the scan instead of having it typed.
//
// The grammar is `ubs_proto::pairing`'s, compiled into ubs-wasm and shared with the CLI; these need the module loaded (`initCrypto`).
import { parsePairingLink as wasmParse, pairingLink as wasmLink } from '@/crypto';

/** `<server>/pair#<code>`. */
export const pairingLink = (serverUrl: string, code: string): string => wasmLink(serverUrl, code);

/** Splits a scanned or pasted link into its server and code; a bare code has no server. Throws for anything link-shaped that is not one. */
export function parsePairingLink(input: string): { serverUrl: string | null; code: string } {
  const parts = wasmParse(input);
  return parts.length === 2 ? { serverUrl: parts[0]!, code: parts[1]! } : { serverUrl: null, code: parts[0]! };
}
