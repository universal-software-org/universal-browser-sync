import { describe, expect, it } from 'vitest';

import { wipeBookmarks } from '@/background/wipe';

import { FakeBookmarks, ROOTS } from './fake-bookmarks';

describe('replacing local bookmarks', () => {
  for (const flavor of ['chrome', 'firefox'] as const) {
    it(`removes everything under the permanent folders (${flavor})`, async () => {
      const api = new FakeBookmarks(flavor);
      const folder = await api.create({ parentId: ROOTS[flavor].toolbar!, title: 'Work' });
      await api.create({ parentId: folder.id, title: 'Nested', url: 'https://nested.example/' });
      await api.create({ parentId: ROOTS[flavor].other!, title: 'Loose', url: 'https://loose.example/' });

      expect(await wipeBookmarks(api)).toBe(2);

      const [tree] = await api.getTree();
      const left = tree!.children!.flatMap((root) => root.children ?? []);
      expect(left).toEqual([]);
      // The permanent folders stay.
      expect(tree!.children!.length).toBeGreaterThan(0);
    });
  }

  it('leaves managed and browser-synced nodes alone, and carries on after one fails', async () => {
    const calls: string[] = [];
    const node = (id: string, extra: object = {}) => ({ id, title: id, ...extra });
    const api = {
      getTree: async () => [
        node('0', {
          children: [
            node('1', {
              children: [
                node('mine'),
                node('managed', { unmodifiable: 'managed' }),
                node('google', { syncing: true }),
                node('stuck'),
                node('also-mine'),
              ],
            }),
          ],
        }),
      ],
      removeTree: async (id: string) => {
        calls.push(id);
        if (id === 'stuck') throw new Error('nope');
      },
    };
    expect(await wipeBookmarks(api)).toBe(2);
    expect(calls).toEqual(['mine', 'stuck', 'also-mine']);
  });
});
