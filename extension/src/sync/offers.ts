// Small changes the push channel brought along with the news of them, until the next sync.
import type { RecordChange } from '@/api/client';

/** More records than this are better pulled. */
const MAX_RECORDS = 500;

/**
 * One offer per collection: the changes since the last sync joined into one, or none if any is
 * missing, which only a pull brings. The engine checks that an offer starts where it has read up to.
 */
export class Offers {
  /** null: something wasn't brought along, so the collection has to be pulled. */
  private readonly waiting = new Map<string, RecordChange | null>();

  add(change: RecordChange): void {
    const before = this.waiting.get(change.collection);
    this.waiting.set(change.collection, before === undefined ? change : before && join(before, change));
  }

  /** The collection changed, without the records. */
  announced(collection: string): void {
    this.waiting.set(collection, null);
  }

  /** The collections with news no sync has taken yet. */
  names(): string[] {
    return [...this.waiting.keys()];
  }

  /** The news of a collection, for a sync that starts now: null if it has to pull, undefined if there is none. */
  take(collection: string): RecordChange | null | undefined {
    const change = this.waiting.get(collection);
    this.waiting.delete(collection);
    return change;
  }
}

/** Both changes as one, as a single pull would get them; null if they don't follow on each other. */
function join(first: RecordChange, second: RecordChange): RecordChange | null {
  if (second.since !== first.page.last_modified || second.page.epoch !== first.page.epoch) return null;
  const newer = new Set(second.page.records.map((r) => r.id));
  const records = [...first.page.records.filter((r) => !newer.has(r.id)), ...second.page.records];
  if (records.length > MAX_RECORDS) return null;
  return { ...second, since: first.since, page: { ...second.page, records } };
}
