// Which server addresses may use plain http.
//
// Records are end-to-end encrypted, but over http the device token and the
// login are visible and a network attacker can alter responses, so http is
// limited to this machine and the local network.

/** Loopback: traffic never leaves this machine. */
export function isLoopbackHost(hostname: string): boolean {
  const h = hostname.toLowerCase();
  return h === 'localhost' || h === '[::1]' || /^127(\.\d{1,3}){3}$/.test(h);
}

/** Loopback, private ranges (RFC 1918, link-local, IPv6 ULA) and local-only names. Not proof the address is private, only a guard against mistakes. */
export function isPrivateHost(hostname: string): boolean {
  const h = hostname.toLowerCase();
  if (isLoopbackHost(h)) return true;
  const v4 = /^(\d{1,3})\.(\d{1,3})\.\d{1,3}\.\d{1,3}$/.exec(h);
  if (v4) {
    const a = Number(v4[1]);
    const b = Number(v4[2]);
    return a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 169 && b === 254);
  }
  if (h.startsWith('[')) return /^\[(f[cd][0-9a-f]{2}|fe[89ab][0-9a-f]):/.test(h);
  // A bare name such as "tower" can only be resolved on the local network.
  return !h.includes('.') || /\.(local|lan|home\.arpa|internal)$/.test(h);
}

/** Plain http to something other than this machine: allowed, but worth a warning. */
export function isInsecureServer(url: string): boolean {
  try {
    const parsed = new URL(url.trim());
    return parsed.protocol === 'http:' && !isLoopbackHost(parsed.hostname);
  } catch {
    return false;
  }
}

export const INSECURE_WARNING =
  'This connection is not encrypted. Your tabs and history stay encrypted, but anyone on the network can see that you sync, use your device token, and tamper with replies. Use it only on a network you trust.';
