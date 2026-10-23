// Server addresses the user has signed in to, offered as suggestions in the server field.
// Addresses only (no logins or keys), and kept after sign-out so a returning user can pick one.
import { storage } from 'wxt/utils/storage';

const MAX_KNOWN = 8;

export const knownServersItem = storage.defineItem<string[]>('local:knownServers', { fallback: [] });

/** Most recently used first. */
export async function knownServers(): Promise<string[]> {
  return knownServersItem.getValue();
}

export async function rememberServer(serverUrl: string): Promise<void> {
  const others = (await knownServersItem.getValue()).filter((s) => s !== serverUrl);
  await knownServersItem.setValue([serverUrl, ...others].slice(0, MAX_KNOWN));
}
