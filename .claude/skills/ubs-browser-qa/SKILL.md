---
name: ubs-browser-qa
description: Run real-browser and Android device QA for universal-browser-sync (Playwright Chromium/Firefox E2E, desktop Brave/Chrome/Firefox checks, and Firefox/Brave Android device verification). Use when verifying extension UI, bookmark/tab/history sync in real browsers, or Android browser behavior.
---

# Browser & Device QA for universal-browser-sync

`ubs-verify` checks the formal model, property tests, and unit/server suites against a fake browser API. Use this skill when the change needs **real browser or Android device verification** (extension UI, bookmark bar ordering, browser-specific API quirks, sideload/store builds, or cross-device sync).

## 1. Playwright E2E (Chromium + Firefox MV3)

From `/home/kdo/github/universal-browser-sync/extension`:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
npm run test:e2e
```

- Rebuilds WASM, builds both Chrome and Firefox MV3 e2e bundles, and runs `e2e/sync.spec.ts`, `e2e/firefox.spec.ts`, `e2e/load.spec.ts` and `e2e/ui-audit.spec.ts` against a real dev server.
- `ui-audit.spec.ts` checks every popup and settings screen for contrast, overflow, wrapping, touch targets and accessible names; its pictures are in `test-results/ui-audit/`.
- To run a single spec or test: `npx playwright test e2e/sync.spec.ts -g "<pattern>"` (after `npm run wasm && npx wxt build --mode e2e`).
- For the large-blob E2E test, set `UBS_E2E_BIG_MIB=10` (or desired size).

## 2. Desktop browser manual / build checks

- Full production builds: `npm run build` (Chrome + Firefox MV3) or `npm run zip:sideload` (for sideloading).
- Verify against the real target browser (Chrome, Brave, Firefox) when checking store-only or browser-specific behavior (bookmark bar root mapping, manifest permissions, popup layout, service worker wakeups).

## 3. Android device / emulator QA (Firefox for Android, Brave Android)

- **In T3 Code:** Always use the T3 device tools so the user can watch in the Device panel:
  1. `device_list` to get `hostId` and `deviceId`.
  2. `device_open` to get the bound `agent-device` command for launches, taps, text input, alerts, and screenshots.
  3. `device_screenshot` to inspect the screen.
- **Use `adb` only for** installing APKs/XPIs, `adb reverse` port forwarding to the local dev server, and reading `adb logcat`—never for UI taps or screenshots when T3 device tools are available.
- Confirm the Android device can reach the sync server (e.g., via `adb reverse tcp:<port> tcp:<port>` or Tailscale) before testing sync flows.

## 4. Reporting QA results

Report concisely with concrete evidence:
- **Targets tested:** exact browser/device versions and build mode (`e2e`, `build`, `zip:sideload`).
- **Commands & results:** pass/fail counts, plus screenshots for any UI/layout check.
- **Repro first:** if a bug surfaces, capture exact steps and logs/screenshots before proposing a fix.
- **Not tested:** explicitly state which targets were skipped (e.g., Firefox for Android, Brave Android, incognito, Chrome Web Store build).
