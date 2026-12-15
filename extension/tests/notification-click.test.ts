import { fakeBrowser } from 'wxt/testing/fake-browser';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { Controller } from '@/background/controller';

/** What the browser's notification click listener runs (start() wires it up, with much else besides). */
const click = (id: string) =>
  (new Controller('chrome') as unknown as { onNotificationClick(id: string): Promise<void> }).onNotificationClick(id);

describe('clicking a notification', () => {
  beforeEach(() => fakeBrowser.reset());
  afterEach(() => vi.restoreAllMocks());

  it('on a received tab brings that tab to the front and clears the notification', async () => {
    const tab = await fakeBrowser.tabs.create({ url: 'https://example.org/sent', active: false });
    const update = vi.spyOn(fakeBrowser.tabs, 'update');
    const clear = vi.spyOn(fakeBrowser.notifications, 'clear');

    await click(`ubs-tab:${tab.id}`);

    await vi.waitFor(() => expect(clear).toHaveBeenCalledWith(`ubs-tab:${tab.id}`));
    expect(update).toHaveBeenCalledWith(tab.id, { active: true });
  });

  it('on a saved file shows it in its folder, and leaves other notifications alone', async () => {
    const show = vi.fn();
    (fakeBrowser as unknown as { downloads: { show: typeof show } }).downloads = { show };
    const clear = vi.spyOn(fakeBrowser.notifications, 'clear');

    await click('ubs-file:42');
    await vi.waitFor(() => expect(show).toHaveBeenCalledWith(42));
    expect(clear).toHaveBeenCalledWith('ubs-file:42');

    clear.mockClear();
    await click('someone-elses-notification');
    expect(clear).not.toHaveBeenCalled();
  });
});
