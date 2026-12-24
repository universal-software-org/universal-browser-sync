import { fakeBrowser } from 'wxt/testing/fake-browser';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { Controller } from '@/background/controller';

/** A controller whose push channel is a stub, with the window and power listeners wired up. */
function controllerWithPush() {
  delete (fakeBrowser as unknown as Record<string, unknown>).idle; // not what is under test, and not implemented
  const check = vi.fn();
  const controller = new Controller('chrome') as unknown as {
    push: { check: () => void };
    watchPowerAndWindows(): void;
  };
  controller.push = { check };
  controller.watchPowerAndWindows();
  return check;
}

describe('a browser window coming to the front', () => {
  beforeEach(() => fakeBrowser.reset());
  afterEach(() => vi.restoreAllMocks());

  it('checks the push connection when a window takes focus (a frozen browser wakes)', () => {
    const check = controllerWithPush();
    fakeBrowser.windows.onFocusChanged.trigger(1);
    expect(check).toHaveBeenCalledOnce();
  });

  it('ignores focus leaving every window', () => {
    const check = controllerWithPush();
    fakeBrowser.windows.onFocusChanged.trigger(fakeBrowser.windows.WINDOW_ID_NONE);
    expect(check).not.toHaveBeenCalled();
  });
});
