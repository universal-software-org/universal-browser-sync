import { Decoder, Encoder } from 'cbor-x';

// Plain CBOR maps and byte strings only: cbor-x's record extension and typed
// array tags are not understood by the server's decoder. Server timestamps are
// encoded as 64-bit integers, which cbor-x would otherwise decode as BigInt.
const options = {
  useRecords: false,
  tagUint8Array: false,
  mapsAsObjects: true,
  variableMapSize: true,
  int64AsNumber: true,
} as const;
const encoder = new Encoder(options);
const decoder = new Decoder(options);

export const encodeCbor = (value: unknown) => encoder.encode(value) as Uint8Array<ArrayBuffer>;
export const decodeCbor = (bytes: Uint8Array): unknown => decoder.decode(bytes);
