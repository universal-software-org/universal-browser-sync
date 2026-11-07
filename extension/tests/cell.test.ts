import { describe, expect, it } from 'vitest';

import vectors from '../../docs/cell-vectors.json';

import { channelCell, isCell, joinToken, splitToken } from '@/lib/cell';

describe('cells', () => {
  it('are c1 to c1023', () => {
    expect(isCell('c1')).toBe(true);
    expect(isCell('c1023')).toBe(true);
    for (const bad of ['', 'c', 'c0', 'c01', 'c1024', 'C1', 'd1', 'c1a']) expect(isCell(bad)).toBe(false);
  });

  it('split tokens at the first dot', () => {
    expect(splitToken('c7.abc')).toEqual({ cell: 'c7', secret: 'abc' });
    expect(splitToken(joinToken('c12', 'x.y'))).toEqual({ cell: 'c12', secret: 'x.y' });
    expect(splitToken('abc')).toBeNull();
    expect(splitToken('c7.')).toBeNull();
    expect(splitToken('c0.abc')).toBeNull();
  });

  // The same channel IDs as the server's ubs_proto::cell tests.
  it('read the cell from a channel ID', () => {
    expect(channelCell('ABK7Q2MXF4PZ9RTB3D')).toBe('c1');
    expect(channelCell('BAK7Q2MXF4PZ9RTB3D')).toBe('c32');
    expect(channelCell('7787Q2MXF4PZ9RTB3D')).toBe('c1023');
    expect(channelCell('AAK7Q2')).toBeNull();
    expect(channelCell('ab')).toBeNull();
    expect(channelCell('a!K7Q2')).toBeNull();
  });

  // `docs/cell-vectors.json` is run by ubs_proto::cell too, so the two copies of these rules can't drift.
  it('agree with the shared vectors', () => {
    for (const cell of vectors.valid_cells) expect(isCell(cell), cell).toBe(true);
    for (const cell of vectors.invalid_cells) expect(isCell(cell), cell).toBe(false);
    for (const t of vectors.tokens) {
      expect(splitToken(t.token), t.token).toEqual(t.cell === null ? null : { cell: t.cell, secret: t.secret });
    }
    for (const c of vectors.channels) expect(channelCell(c.id), c.id).toBe(c.cell);
  });
});
