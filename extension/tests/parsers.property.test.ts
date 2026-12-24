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

/** Text the fields would hold in a record that is mostly well formed, with hostile values mixed in. */
const jsonString = (arb: fc.Arbitrary<string>) => arb.map((v) => JSON.stringify(v));
const usualUrl = jsonString(
  fc.oneof(
    fc.constantFrom(
      'https://example.com/',
      'http://a.b/c?d=1',
      'ftp://h/f',
      'javascript:alert(1)',
      'chrome://x',
      'HTTP://A.B/',
    ),
    fc.string({ maxLength: 40 }).map((p) => `https://x.example/${p}`),
    fc.string({ minLength: 4100, maxLength: 4200 }).map((p) => `https://x.example/${p}`),
  ),
);
/** Usually `good`, now and then `bad`: a record that is wrong in every field is rejected at the first. */
const mostly = (good: fc.Arbitrary<string>, bad: fc.Arbitrary<string> = hostileText) =>
  fc.oneof({ weight: 9, arbitrary: good }, { weight: 1, arbitrary: bad });
const shortId = mostly(jsonString(fc.string({ minLength: 1, maxLength: 60 })));
const oneOf = (...parts: string[]) => mostly(fc.constantFrom(...parts.map((p) => JSON.stringify(p))));
/** A JSON object built from fields that each come as JSON text; some fields may be left out. */
const record = (fields: Record<string, fc.Arbitrary<string>>) =>
  fc
    .tuple(
      ...Object.entries(fields).map(([key, arb]) =>
        fc.option(arb, { nil: undefined, freq: 8 }).map((v) => [key, v] as const),
      ),
    )
    .map(
      (entries) =>
        JSON.parse(
          `{${entries
            .filter(([, v]) => v !== undefined)
            .map(([k, v]) => `${JSON.stringify(k)}:${v}`)
            .join(',')}}`,
        ) as unknown,
    );

/** How many generated cases each parser accepted: a rule that no accepted value ever reaches checks nothing. */
const accepted: Record<string, number> = {};
const reach = (name: string) => {
  accepted[name] = (accepted[name] ?? 0) + 1;
};
const assertReached = (...names: string[]) => {
  if (SEED === undefined)
    for (const name of names) expect(accepted[name] ?? 0, `${name} was never accepted`).toBeGreaterThan(0);
};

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
      fc.property(
        fc.oneof(
          anyJson,
          objectOf(['type', 'parentId', 'title', 'url', 'children']),
          record({
            type: oneOf('folder', 'bookmark', 'separator'),
            parentId: shortId,
            title: fc.oneof(
              jsonString(fc.string({ maxLength: 40 })),
              jsonString(fc.string({ minLength: 1000, maxLength: 1100 })),
              hostileText,
            ),
            url: usualUrl,
            children: fc.oneof(
              jsonString(fc.string()).map((v) => `[${v},${v}]`),
              fc.constant('[]'),
              hostileText,
            ),
          }),
        ),
        (data) => {
          const r = parseBookmarkRecord(data);
          if (!r) return;
          reach(`bookmark ${r.type}`);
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
        },
      ),
      params,
    );
    assertReached('bookmark folder', 'bookmark bookmark', 'bookmark separator');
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
      fc.property(
        fc.oneof(
          anyJson,
          objectOf(keys),
          // A file has the most fields, and is only accepted when all are good.
          ...(['openTab', 'file', 'file', 'file', 'receipt'] as const).map((kind) =>
            record({
              kind: oneOf(kind),
              id: shortId,
              sent: mostly(
                fc.integer({ min: NOW - 16 * 24 * 3600 * 1000, max: NOW + 2 * 24 * 3600 * 1000 }).map(String),
              ),
              senderDeviceId: shortId,
              senderName: jsonString(fc.string({ maxLength: 100 })),
              url: usualUrl,
              title: hostileText,
              blobId: shortId,
              name: jsonString(fc.string({ minLength: 1, maxLength: 300 })),
              size: mostly(fc.integer({ min: -2, max: 3 * 1024 ** 3 }).map(String)),
              mime: hostileText,
              key: oneOf('A'.repeat(44), 'A'.repeat(43)),
              ref: shortId,
              status: oneOf('opened', 'saved', 'refused', 'failed', 'received'),
            }),
          ),
        ),
        (data) => {
          for (const c of [parseOpenTab(data, NOW), parseFile(data, NOW), parseReceipt(data, NOW)]) {
            if (!c) continue;
            reach(`command ${c.kind}`);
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
        },
      ),
      params,
    );
    assertReached('command openTab', 'command file', 'command receipt');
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
    fc.assert(
      fc.property(
        fc.oneof(
          anyJson,
          objectOf(['name', 'browser', 'files', 'login']),
          record({
            name: mostly(jsonString(fc.string({ maxLength: 140 }))),
            browser: oneOf('firefox', 'chrome', 'other', 'safari'),
            files: mostly(fc.constantFrom('true', 'false'), hostileText),
          }),
        ),
        (data) => {
          if (!isDeviceMeta(data)) return;
          reach('device details');
          expect(['firefox', 'chrome', 'other']).toContain(data.browser);
          expect(data.name.length > 0 && data.name.length <= 128).toBe(true);
          expect(data.files === undefined || typeof data.files === 'boolean').toBe(true);
        },
      ),
      params,
    );
    assertReached('device details');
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
