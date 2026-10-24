// What a pairing QR code holds: a link to the server's `/pair` help page with the code in the
// fragment, like Firefox's `firefox.com/pair#…`. The fragment never reaches a server, and the
// new device learns the server from the scan instead of having it typed.

/** `<server>/pair#<code>`. */
export function pairingLink(serverUrl: string, code: string): string {
  return `${serverUrl.replace(/\/+$/, '')}/pair#${code}`;
}

/** Splits a scanned or pasted link into its server and code; a bare code has no server. */
export function parsePairingLink(input: string): { serverUrl: string | null; code: string } {
  const text = input.trim();
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    return { serverUrl: null, code: text };
  }
  const path = url.pathname.replace(/\/+$/, '');
  if ((url.protocol !== 'https:' && url.protocol !== 'http:') || !path.endsWith('/pair') || url.hash.length < 2) {
    throw new Error('That is not a pairing link');
  }
  return { serverUrl: url.origin + path.slice(0, -'/pair'.length), code: decodeURIComponent(url.hash.slice(1)) };
}
