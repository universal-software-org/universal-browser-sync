// A device's name and browser. The server only ever stores them sealed: under the
// account key for devices already in the account, and under a key from the pairing
// code's secret while a new device is being added.
import type { Device } from '@/api/client';
import type { AccountKey, PairingCode } from '@/crypto';

import { decodeJson, encodeJson, fromBase64, toBase64 } from './bytes';

export type BrowserKind = 'firefox' | 'chrome' | 'other';

export interface DeviceMetaData {
  name: string;
  browser: BrowserKind;
  /** The device accepts files from the account's other devices. Absent means no. */
  files?: boolean;
}

/** A device as its own account sees it. */
export interface DeviceInfo {
  id: string;
  name: string;
  /** null while the device has not set its details yet. */
  browser: BrowserKind | null;
  /** Whether the device said it accepts files. */
  receivesFiles: boolean;
  last_seen: number;
  current: boolean;
}

export const UNNAMED_DEVICE = 'Unnamed device';
export const MAX_DEVICE_NAME = 64;
const DEVICES_COLLECTION = 'devices';
const SCHEMA = 1;

function valid(value: unknown): value is DeviceMetaData {
  const v = value as Partial<DeviceMetaData> | null;
  return (
    typeof v?.name === 'string' &&
    v.name.length > 0 &&
    v.name.length <= MAX_DEVICE_NAME * 2 &&
    (v.browser === 'firefox' || v.browser === 'chrome' || v.browser === 'other') &&
    (v.files === undefined || typeof v.files === 'boolean')
  );
}

/** Seals a device's details under the account key, bound to the device ID. Returns base64. */
export function sealDeviceMeta(key: AccountKey, deviceId: string, meta: DeviceMetaData): string {
  const keys = key.collection(DEVICES_COLLECTION);
  try {
    return toBase64(keys.encrypt(deviceId, SCHEMA, encodeJson(meta)));
  } finally {
    keys.free();
  }
}

/** Decrypts every device's details; a device that has none (or whose blob does not open) is "unnamed". */
export function openDevices(key: AccountKey, devices: Device[]): DeviceInfo[] {
  const keys = key.collection(DEVICES_COLLECTION);
  try {
    return devices.map((d) => {
      let meta: DeviceMetaData | null = null;
      if (d.meta) {
        try {
          const data = decodeJson<unknown>(keys.decrypt(d.id, SCHEMA, fromBase64(d.meta)));
          if (valid(data)) meta = data;
        } catch {
          // Written by something that does not hold this account's key; treat as unnamed.
        }
      }
      return {
        id: d.id,
        name: meta?.name ?? UNNAMED_DEVICE,
        browser: meta?.browser ?? null,
        receivesFiles: meta?.files === true,
        last_seen: d.last_seen,
        current: d.current,
      };
    });
  } finally {
    keys.free();
  }
}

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
    return valid(data) ? data : null;
  } catch {
    return null;
  }
}

/** What the offering device said, or null if it doesn't open: then the code isn't from this offer. */
export function openOfferMeta(code: PairingCode, sealed: string): OfferMetaData | null {
  try {
    const data = decodeJson<unknown>(code.openDeviceInfo(false, fromBase64(sealed)));
    return valid(data) && typeof (data as Partial<OfferMetaData>).login === 'string' ? (data as OfferMetaData) : null;
  } catch {
    return null;
  }
}
