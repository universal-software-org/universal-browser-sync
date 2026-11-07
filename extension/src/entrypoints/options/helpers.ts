import { browser } from 'wxt/browser';

import type { OptionalPermission } from '@/lib/optional-permissions';

export const POLL_MS = 1_000;

export function formatSas(sas: string): string {
  return `${sas.slice(0, 3)} ${sas.slice(3)}`;
}

export function cameraMessage(err: unknown): string {
  const name = err instanceof DOMException ? err.name : '';
  if (name === 'NotAllowedError') {
    return 'Camera access was denied. Allow it for this page, take a photo of the code, or type it.';
  }
  if (name === 'NotFoundError') return 'No camera found. Type the code instead.';
  return `Could not use the camera: ${err instanceof Error ? err.message : String(err)}`;
}

/**
 * Asks for an optional browser permission, throwing `denied` when it is refused. Must be the first
 * await in the click's handler: awaiting anything before it makes Firefox drop the user gesture.
 */
export async function requestPermission(name: OptionalPermission | 'downloads', denied: string): Promise<void> {
  if (!(await browser.permissions.request({ permissions: [name] }))) throw new Error(denied);
}

/** Gives an optional permission back; best effort. */
export async function releasePermission(name: OptionalPermission | 'downloads'): Promise<void> {
  await browser.permissions.remove({ permissions: [name] }).catch(() => false);
}

/**
 * Saves a switch that may need an optional browser permission: asked for before `save` when turning on (as the first await, inside the
 * click's gesture), given back after it when turning off. `granted` runs after a grant and may throw to refuse it (the permission is
 * then given back). Throws what went wrong; the caller reverts its checkbox.
 */
export async function saveToggle(options: {
  on: boolean;
  /** The permission to hold while the switch is on, and what to say when it is refused. */
  permission?: { name: OptionalPermission | 'downloads'; denied: string };
  granted?: () => void;
  save: () => Promise<unknown>;
}): Promise<void> {
  const { on, permission, granted, save } = options;
  if (permission && on) {
    await requestPermission(permission.name, permission.denied);
    try {
      granted?.();
    } catch (err) {
      await releasePermission(permission.name);
      throw err;
    }
  }
  await save();
  if (permission && !on) await releasePermission(permission.name);
}
