// Every rule about a share-history entry's status in one place: the statuses, how far along each is (so a late receipt never moves an
// entry back), which entries are still live, and which actions a row offers. The history, the background and the UI all ask this file.
import type { ReceiptStatus } from '@/sync/commands';

import type { ShareEntry } from './page-state';

/**
 * Where a tab or file sent from or to this device has got to. Sent: `queued` (offline) or
 * `waiting`, `sending`, then `sent` or `failed`; a receipt from the other device moves it on to
 * `opened`, `received`, `saved`, `refused` or `unsaved` (it couldn't save it). A file can be
 * `cancelled` until then, which deletes it from the server. Received: tabs are
 * `opened`; files `saved`, `received` (waiting in the inbox for the user to save, on Android),
 * `refused` (receiving was off) or `unsaved`.
 */
export type ShareStatus =
  | 'queued'
  | 'waiting'
  | 'sending'
  | 'sent'
  | 'failed'
  | 'cancelled'
  | 'opened'
  | 'received'
  | 'saved'
  | 'refused'
  | 'unsaved';

/** Sent files the other device hasn't got yet: cancelling deletes them from the server. */
export const CANCELLABLE_STATUSES: readonly ShareStatus[] = ['queued', 'waiting', 'sending', 'failed', 'sent'];

/** Which actions a row of the share history offers (the UI shows the buttons, the background checks the same). */
export const canRetry = (e: ShareEntry): boolean =>
  e.direction === 'sent' && e.kind === 'file' && e.status === 'failed' && !e.noFile;
export const canCancel = (e: ShareEntry): boolean =>
  e.direction === 'sent' && e.kind === 'file' && CANCELLABLE_STATUSES.includes(e.status) && !e.noFile;
export const canDiscard = (e: ShareEntry): boolean =>
  e.direction === 'received' && e.chunks !== undefined && e.status === 'received';

/** Still moving, or a file still waiting in the inbox to be saved: never forgotten. */
export function isActive(e: ShareEntry): boolean {
  return e.status === 'waiting' || e.status === 'sending' || e.status === 'queued' || e.chunks !== undefined;
}

/** How far along a status is, so a late or repeated receipt never moves an entry back. */
const RANK: Record<ShareStatus, number> = {
  queued: 0,
  waiting: 0,
  sending: 1,
  failed: 1,
  // A receipt still moves it on: the other device got it first.
  cancelled: 1,
  sent: 2,
  received: 3,
  opened: 4,
  saved: 4,
  refused: 4,
  unsaved: 4,
};

/** Whether `status` is no earlier than `than` in an entry's progress; a late or repeated receipt never moves an entry back. */
export function isAtLeast(status: ShareStatus, than: ShareStatus): boolean {
  return RANK[status] >= RANK[than];
}

export const FROM_RECEIPT: Record<ReceiptStatus, ShareStatus> = {
  opened: 'opened',
  received: 'received',
  saved: 'saved',
  refused: 'refused',
  failed: 'unsaved',
};

/** A sent file whose sending the last background stopped in the middle of: it is queued again, to carry on after the next sync. */
export const interruptedSend = (e: ShareEntry): boolean =>
  e.direction === 'sent' && e.kind === 'file' && (e.status === 'waiting' || e.status === 'sending');
