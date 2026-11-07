import { describe, expect, it } from 'vitest';

import { type Cursor, cursorPhase } from '../src/sync/engine';

const cursor = (over: Partial<Cursor>): Cursor => ({ since: 0, lastModified: 0, complete: false, ...over });

describe('cursorPhase', () => {
  it('starts over a pull from the start, however far it got', () => {
    expect(cursorPhase(cursor({}))).toBe('fresh');
    expect(cursorPhase(cursor({ full: true, since: 40, afterId: 'a' }))).toBe('fresh');
  });
  it('resumes an interrupted incremental pull', () => {
    expect(cursorPhase(cursor({ since: 40, afterId: 'a', lastModified: 50 }))).toBe('resuming');
    expect(cursorPhase(cursor({ since: 40 }))).toBe('resuming');
  });
  it('knows a finished pull', () => {
    expect(cursorPhase(cursor({ since: 50, lastModified: 50, complete: true }))).toBe('complete');
  });
});
