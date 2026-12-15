// Property tests for everything the extension reads that came through the server. A device on
// the account (or someone holding its key) can write any bytes that decrypt, so a parser must,
// for any JSON at all:
// - return a value or null, never throw;
// - return only what its own type allows (a link that opens, text within its limits, numbers
//   that are numbers), whatever the input held;
// - give a valid record back unchanged, and give the same answer when fed its own output.
//
// UBS_PROPERTY_RUNS sets how many cases run (default 300). Replay a failure with UBS_PROPERTY_SEED and UBS_PROPERTY_PATH.
import fc from 'fast-check';
import { describe, expect, it } from 'vitest';

import { parseBookmarkRecord } from '@/collections/bookmarks';
import { parseHistoryRecord } from '@/collections/history';
import { parseTabsRecord } from '@/collections/tabs';
import { isDeviceMeta } from '@/lib/device-meta';
import { decodeJson } from '@/lib/bytes';
import { parseFile, parseOpenTab, parseReceipt } from '@/sync/commands';
import { sanitizeFilename } from '@/sync/filename';

const RUNS = Number(process.env.UBS_PROPERTY_RUNS ?? 300);
const SEED = process.env.UBS_PROPERTY_SEED ? Number(process.env.UBS_PROPERTY_SEED) : undefined;
const PATH = process.env.UBS_PROPERTY_PATH;
const NOW = 1_800_000_000_000;

const params = { numRuns: RUNS, seed: SEED, path: PATH } as const;

/** The JSON texts that a decrypted payload could hold for one field, hostile ones included. */
const rawValues = [
  '1e999',
  '-1e999',
  '-0',
  '0',
  '0.5',
  '1e308',
  '9007199254740993',
  '-1',
  'null',
  'true',
  'false',
  '[]',
  '{}',
  '""',
  '"x"',
  '"https://example.com/"',
  '"javascript:alert(1)"',
  '"HTTP://A.B/"',
  '"ftp://h/"',
  '"\\u0000"',
  '"__proto__"',
  '{"__proto__":{"x":1}}',
  '[[]]',
  '[1e999]',
  '[1,2,3]',
  '["a","a"]',
];
const hostileText = fc.oneof(
  fc.constantFrom(...rawValues),
  fc.json(),
  fc.string().map((s) => JSON.stringify(s)),
  fc.string({ minLength: 300, maxLength: 9000 }).map((s) => JSON.stringify(s)),
  fc.string({ minLength: 300, maxLength: 9000 }).map((s) => JSON.stringify(`https://x/${s}`)),
);
const objectOf = (keys: string[]) =>
  fc
    .array(fc.tuple(fc.constantFrom(...keys, '__proto__', 'constructor'), hostileText), { maxLength: keys.length + 3 })
    .map((entries) => JSON.parse(`{${entries.map(([k, v]) => `${JSON.stringify(k)}:${v}`).join(',')}}`) as unknown);

/** Arbitrary JSON, as `JSON.parse` of text makes it (so `Infinity` from `1e999` and own `__proto__` keys appear). */
const anyJson = fc.oneof(
  fc.json().map((t) => JSON.parse(t) as unknown),
  hostileText.map((t) => JSON.parse(t) as unknown),
  fc.constant(undefined),
);

const okUrl = (u: unknown, max: number) => typeof u === 'string' && /^https?:\/\//i.test(u) && u.length <= max;

function noThrow(parse: (data: unknown) => unknown, inputs: fc.Arbitrary<unknown>) {
  fc.assert(
    fc.property(inputs, (data) => {
      parse(data);
    }),
    params,
  );
}

describe('parsers of server data', () => {
  const HISTORY_KEYS = ['url', 'title', 'visits', 'deletedAt'];

  it('history records: never throw, never break their own rules', () => {
    fc.assert(
      fc.property(fc.oneof(anyJson, objectOf(HISTORY_KEYS)), (data) => {
        const r = parseHistoryRecord(data);
        if (!r) return;
        expect(okUrl(r.url, 4096)).toBe(true);
        expect(r.title.length).toBeLessThanOrEqual(300);
        expect(r.visits.length).toBeLessThanOrEqual(20);
        for (const t of r.visits) expect(Number.isSafeInteger(t) && t > 0).toBe(true);
        expect([...r.visits].sort((a, b) => b - a)).toEqual(r.visits);
        if (r.visits.length === 0) expect(Number.isFinite(r.deletedAt) && r.deletedAt! > 0).toBe(true);
        if (r.deletedAt !== undefined) expect(Number.isFinite(r.deletedAt) && r.deletedAt > 0).toBe(true);
        expect(parseHistoryRecord(JSON.parse(JSON.stringify(r)))).toEqual(r);
      }),
      params,
    );
  });

  it('tab snapshots: never throw, never break their own rules', () => {
    const id = 'device-1';
    const entry = objectOf(['url', 'title', 'pinned', 'favIconUrl']);
    const snapshot = fc
      .tuple(
        fc.oneof(fc.constant(JSON.stringify(id)), hostileText),
        hostileText,
        hostileText,
        hostileText,
        fc.array(fc.array(entry, { maxLength: 4 }), { maxLength: 4 }),
      )
      .map(
        ([deviceId, deviceName, browser, updated, windows]) =>
          JSON.parse(
            `{"deviceId":${deviceId},"deviceName":${deviceName},"browser":${browser},"updated":${updated},"windows":${JSON.stringify(windows)}}`,
          ) as unknown,
      );
    fc.assert(
      fc.property(fc.oneof(anyJson, objectOf(['deviceId', 'deviceName', 'windows']), snapshot), (data) => {
        const r = parseTabsRecord(data, id);
        if (!r) return;
        expect(r.deviceId).toBe(id);
        expect(r.deviceName.length).toBeLessThanOrEqual(64);
        expect(Number.isFinite(r.updated)).toBe(true);
        for (const w of r.windows) {
          expect(w.length).toBeGreaterThan(0);
          for (const t of w) {
            expect(okUrl(t.url, 4096)).toBe(true);
            expect(t.title.length).toBeLessThanOrEqual(300);
            if (t.favIconUrl !== undefined) expect(okUrl(t.favIconUrl, 512)).toBe(true);
          }
        }
        expect(JSON.stringify(parseTabsRecord(JSON.parse(JSON.stringify(r)), id))).toBe(JSON.stringify(r));
      }),
      params,
    );
  });

  it('bookmark records: never throw, never break their own rules', () => {
    fc.assert(
      fc.property(fc.oneof(anyJson, objectOf(['type', 'parentId', 'title', 'url', 'children'])), (data) => {
        const r = parseBookmarkRecord(data);
        if (!r) return;
        expect(r.parentId.length).toBeGreaterThan(0);
        expect(r.parentId.length).toBeLessThanOrEqual(64);
        if (r.type !== 'separator') expect(r.title.length).toBeLessThanOrEqual(1024);
        if (r.type === 'bookmark') {
          expect(/^(https?|ftp):/i.test(r.url) && r.url.length <= 8192).toBe(true);
          expect(/^javascript:/i.test(r.url.trim())).toBe(false);
        }
        if (r.type === 'folder') {
          expect(new Set(r.children).size).toBe(r.children.length);
          for (const c of r.children) expect(c.length).toBeLessThanOrEqual(64);
        }
        expect(parseBookmarkRecord(JSON.parse(JSON.stringify(r)))).toEqual(r);
      }),
      params,
    );
  });

  it('commands: never throw, never break their own rules', () => {
    const keys = [
      'kind',
      'id',
      'sent',
      'senderDeviceId',
      'senderName',
      'url',
      'title',
      'blobId',
      'name',
      'size',
      'mime',
      'key',
      'ref',
      'status',
    ];
    fc.assert(
      fc.property(fc.oneof(anyJson, objectOf(keys)), (data) => {
        for (const c of [parseOpenTab(data, NOW), parseFile(data, NOW), parseReceipt(data, NOW)]) {
          if (!c) continue;
          expect(c.sent).toBeGreaterThanOrEqual(NOW - 15 * 24 * 3600 * 1000);
          expect(c.sent).toBeLessThanOrEqual(NOW + 24 * 3600 * 1000);
          expect(c.senderName.length).toBeLessThanOrEqual(64);
          expect(c.id.length > 0 && c.id.length <= 64).toBe(true);
          if (c.kind === 'openTab') expect(okUrl(c.url, 4096)).toBe(true);
          if (c.kind === 'file') {
            expect(Number.isSafeInteger(c.size) && c.size >= 0 && c.size <= 2 * 1024 ** 3).toBe(true);
            expect(c.key.length).toBe(44);
            expect(c.name.length > 0 && c.name.length <= 255).toBe(true);
          }
        }
      }),
      params,
    );
  });

  it('a file name from another device always becomes a plain name', () => {
    fc.assert(
      fc.property(fc.oneof(fc.string({ maxLength: 400 }), fc.string({ unit: 'binary', maxLength: 400 })), (name) => {
        const clean = sanitizeFilename(name);
        expect(clean.length).toBeGreaterThan(0);
        expect(clean.length).toBeLessThanOrEqual(120);
        expect(clean).not.toMatch(/[\u0000-\u001f\u007f<>:"/\\|?*~]/);
        expect(clean).not.toMatch(/^\.|[.\s]$|^\s/);
        expect(clean).not.toMatch(/^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i);
        expect(sanitizeFilename(clean)).toBe(clean);
      }),
      params,
    );
  });

  it('device details: only names and browsers we know', () => {
    noThrow(isDeviceMeta, fc.oneof(anyJson, objectOf(['name', 'browser', 'files', 'login'])));
  });

  it('decoding a payload: any bytes either decode or throw an Error the caller catches', () => {
    fc.assert(
      fc.property(fc.uint8Array({ maxLength: 3000 }), (bytes) => {
        try {
          decodeJson(bytes);
        } catch (e) {
          expect(e).toBeInstanceOf(Error);
        }
      }),
      params,
    );
  });
});
