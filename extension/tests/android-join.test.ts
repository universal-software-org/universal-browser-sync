import { describe, expect, it } from 'vitest';

import { type Flavor } from '@/collections/bookmarks';

import { type Profile, browserProfile } from './bookmark-profile';
import { addDevice, signupDevice } from './helpers';

async function twoProfiles(fa: Flavor, fb: Flavor) {
  const a = await signupDevice();
  const b = await addDevice(a);
  return { a: browserProfile(a, fa, 'a'), b: browserProfile(b, fb, 'b') };
}
async function settle(a: Profile, b: Profile) {
  for (const p of [a, b, a, b]) await p.sync();
}

describe('desktop Brave gets set up with Android Brave (which hides its empty bookmarks bar)', () => {
  it('leaves the desktop bookmarks bar as it was', async () => {
    const { a, b } = await twoProfiles('chrome', 'chrome');
    const bar = a.bookmarks.root('toolbar');
    await a.bookmarks.create({ parentId: bar, title: 'News', url: 'https://news.example/' });
    const work = await a.bookmarks.create({ parentId: bar, title: 'Work' });
    await a.bookmarks.create({ parentId: work.id, title: 'Docs', url: 'https://docs.example/' });
    await a.bookmarks.create({ parentId: bar, title: 'Mail', url: 'https://mail.example/' });
    await a.bookmarks.create({ parentId: a.bookmarks.root('other'), title: 'Later', url: 'https://later.example/' });
    const before = JSON.stringify(a.bookmarks.shape(bar));
    b.bookmarks.hiddenWhenEmpty.add(b.bookmarks.root('toolbar'));

    await settle(a, b);

    expect(JSON.stringify(a.bookmarks.shape(bar))).toEqual(before);
    expect(a.bookmarks.shape(a.bookmarks.root('other'))).toEqual(['Later <https://later.example/>']);
  });
});
