// A device's name and browser while it is being added: sealed under a key from the pairing code's
// secret, since the new device has no account key yet.
import type { PairingCode } from '@/crypto';

import { decodeJson, encodeJson, fromBase64, toBase64 } from './bytes';
import { type DeviceMetaData, isDeviceMeta } from './device-meta';

/** What a signed-in device offering a pairing tells the joining one (`PairingOfferMeta` in Rust). */
export interface OfferMetaData extends DeviceMetaData {
  login: string;
}

/**
 * One side's details for the other, under the pairing code's secret. `isNewDevice` names the
 * side that seals. Returns base64.
 */
export function sealPairingMeta(code: PairingCode, isNewDevice: boolean, meta: DeviceMetaData | OfferMetaData): string {
  return toBase64(code.sealDeviceInfo(isNewDevice, encodeJson(meta)));
}

/** What the joining device said it is called, or null if it said nothing readable. */
export function openPairingMeta(code: PairingCode, sealed: string | null | undefined): DeviceMetaData | null {
  if (!sealed) return null;
  try {
    const data = decodeJson<unknown>(code.openDeviceInfo(true, fromBase64(sealed)));
    return isDeviceMeta(data) ? data : null;
  } catch {
    return null;
  }
}

/** What the offering device said, or null if it doesn't open: then the code isn't from this offer. */
export function openOfferMeta(code: PairingCode, sealed: string): OfferMetaData | null {
  try {
    const data = decodeJson<unknown>(code.openDeviceInfo(false, fromBase64(sealed)));
    return isDeviceMeta(data) && typeof (data as Partial<OfferMetaData>).login === 'string'
      ? (data as OfferMetaData)
      : null;
  } catch {
    return null;
  }
}
