// AES-GCM sealing with a WebCrypto key that lives on this device, for what the extension keeps locally (the persisted account key, see
// keystore.ts). The sealed bytes are `[version(1), iv(12), ciphertext]`, with `[version, utf8(label), 0]` as additional data so a blob
// sealed for one purpose or version does not open as another. Labels outside the Rust table in crates/ubs-crypto/src/labels.rs are listed
// in docs/crypto.md.

const VERSION = 2;
const IV_BYTES = 12;

function aad(version: number, label: string): Uint8Array<ArrayBuffer> {
  const labelBytes = new TextEncoder().encode(label);
  const out = new Uint8Array(1 + labelBytes.length + 1);
  out[0] = version;
  out.set(labelBytes, 1);
  out[1 + labelBytes.length] = 0;
  return out;
}

export async function sealLocal(key: CryptoKey, label: string, plain: Uint8Array): Promise<Uint8Array> {
  const iv = crypto.getRandomValues(new Uint8Array(IV_BYTES));
  const ct = new Uint8Array(
    await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv, additionalData: aad(VERSION, label) },
      key,
      plain as BufferSource,
    ),
  );
  const out = new Uint8Array(1 + IV_BYTES + ct.length);
  out[0] = VERSION;
  out.set(iv, 1);
  out.set(ct, 1 + IV_BYTES);
  return out;
}

/** Throws when the blob is of another version, another label, or damaged. */
export async function openLocal(key: CryptoKey, label: string, sealed: Uint8Array): Promise<Uint8Array> {
  if (sealed[0] !== VERSION || sealed.length < 1 + IV_BYTES) throw new Error('unknown sealed format');
  const plain = await crypto.subtle.decrypt(
    {
      name: 'AES-GCM',
      iv: sealed.slice(1, 1 + IV_BYTES) as BufferSource,
      additionalData: aad(VERSION, label),
    },
    key,
    sealed.slice(1 + IV_BYTES) as BufferSource,
  );
  return new Uint8Array(plain);
}
