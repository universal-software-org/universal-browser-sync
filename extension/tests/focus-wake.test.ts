import { fakeBrowser } from 'wxt/testing/fake-browser';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { Controller } from '@/background/controller';

/** A controller whose push channel is a stub, with the window and power listeners wired up. */
function controllerWithPush(connected: boolean) {
  delete (fakeBrowser as unknown as Record<string, unknown>).idle; // not what is under test, and not implemented
  const reconnectNow = vi.fn();
  const controller = new Controller('chrome') as unknown as {
    push: { connected: boolean; reconnectNow: () => void };
    watchPowerAndWindows(): void;
  };
  controller.push = { connected, reconnectNow };
  controller.watchPowerAndWindows();
  return reconnectNow;
}

describe('a browser window coming to the front', () => {
  beforeEach(() => fakeBrowser.reset());
  afterEach(() => vi.restoreAllMocks());

  it('replaces a push connection that is not up (a frozen browser wakes)', () => {
    const reconnectNow = controllerWithPush(false);
    fakeBrowser.windows.onFocusChanged.trigger(1);
    expect(reconnectNow).toHaveBeenCalledOnce();
  });

  it('leaves a working push connection alone', () => {
    const reconnectNow = controllerWithPush(true);
    fakeBrowser.windows.onFocusChanged.trigger(1);
    expect(reconnectNow).not.toHaveBeenCalled();
  });

  it('ignores focus leaving every window', () => {
    const reconnectNow = controllerWithPush(false);
    fakeBrowser.windows.onFocusChanged.trigger(fakeBrowser.windows.WINDOW_ID_NONE);
    expect(reconnectNow).not.toHaveBeenCalled();
  });
});
