# Mobile browser tests

Manual tests of the Chrome build (`extension/.output/chrome-mv3`) on Android
Chromium browsers. They run in an emulator, because the automated tests cannot
drive a phone browser. Add a row to the log each time you repeat a test or add a new one.

## Setup (as last run)

| Item | Value |
| --- | --- |
| Emulator | Android 10-era AVD `ubs35`, x86_64, KVM, headless (`-no-window -gpu swiftshader_indirect`) |
| Browsers | Vivaldi 8.3.4192.139 (Chrome 156), Brave Beta 1.102.68 |
| Server | `UBS_DEV_EPHEMERAL=1 UBS_DEV_PORT=8080 cargo run --release -p ubs-server --example dev_server`; the emulator reaches the host at `http://10.0.2.2:8080` |
| Extension | Pushed to `/sdcard/Download/ubs-chrome`; Vivaldi: "Load unpacked"; Brave: enable `brave://flags` → "Brave extension support", then load unpacked |
| Driving | `agent-device` for taps and snapshots, `adb` for text and key events, Chrome DevTools (`adb forward` to `chrome_devtools_remote_<pid>`) to watch the service worker's WebSocket |

Practical notes:

- Android freezes a browser in the background, so with one phone, alternate which browser is in the foreground. A pairing code lives 2 minutes.
- Screenshots display at 900x2000, the device is 1080x2400: multiply by 1.2 for `press`.
- Don't press Back during pairing: it resets the form.
- `chrome-extension://` links don't open from `am start`: tap the address bar and type the URL.
- Reloading the unpacked extension (`chrome.runtime.reload()`) locks sync unless "Stay signed in" is on; unlock from the popup page.
- Brave exposes no web content in snapshots; Vivaldi does.

## Results

| Test | Result | Notes |
| --- | --- | --- |
| Extension runs in Vivaldi and Brave Beta | Pass | |
| Pairing Brave to a Vivaldi account | Pass | An expired code leaves an orphan "Unnamed device" in the device list (open issue) |
| Open tabs (Brave → Vivaldi) | Pass | |
| Bookmarks (Brave → Vivaldi) | Pass | Appear under "Mobile bookmarks" |
| Bookmarks made offline, then back online | Pass | Uploaded 6 s after the push socket reconnected |
| History (Brave → Vivaldi) | Pass | |
| Send tab (Vivaldi → Brave) | Pass after fix | Before commit `0e104a29`, a tab sent while Brave was frozen waited 2.5 min or more |
| Send file (Brave → Vivaldi) | Pass | Content matched; the delivery receipt showed "saved on Vivaldi" |
| Offline recovery | Pass | Failures logged, push socket retried with backoff, full sync 5–10 s after the network returned |
| Notification on a received tab | Pass (Vivaldi) | "Tab from Brave on Android" appeared and the tab opened in the background; Vivaldi had notification permission. Brave's own notification still untested (no permission granted) |
| Send tab (Brave → Vivaldi) | Pass, but late | Not delivered in 80 s with Vivaldi in the foreground; delivered a few seconds after an extension page was opened (see findings) |
| Tab sent while the receiver is offline | Not tested | Needs one browser offline and the other online (a per-app network block) |

## Findings

- **Delayed tab delivery (fixed).** When Android froze Brave, the push reconnect hung half-made until the OS gave up (about 2.5 min), and nothing timed it out. `PushChannel` now abandons a connection that is not ready within 10 s (`connectTimeoutMs`) and retries. Re-test: the tab arrived 10 s after Brave came to the foreground.
- **Vivaldi's worker can be dead while the browser is in the foreground.** After Vivaldi had been frozen in the background, DevTools showed no service worker for the extension, only the offscreen document. A tab sent from Brave sat unprocessed for 80 s of foreground use, and arrived within seconds of opening an extension page, which restarts the worker. Brave's worker, in the same situation, reconnected by itself. Nothing restarts a dead worker except an event, and the only periodic one is the 5-minute alarm. The alarm does wake it (measured next).
- **The 5-minute alarm wakes a dead Vivaldi worker.** With no extension page open and Vivaldi in the foreground, a tab sent from Brave at 21:12:52 produced its notification at 21:14:32, exactly 5:00 after the previous notification (21:09:32), when the worker had last been started. So a dead worker costs up to 5 minutes, not forever. Fixed by the window-focus wake below.
- **Foreground wake (fixed).** A probe build logged which extension events fire when Vivaldi returns to the foreground: `windows.onFocusChanged` fires (twice: focus lost, focus gained) and wakes a dead worker; `tabs.onActivated` and `idle` did not. The controller now listens for it and replaces a push connection that is not up. Re-test with the worker dead (`sw: 0` in DevTools): a tab sent from Brave at 21:24:10 produced its notification at 21:24:12.
- **Backoff while offline** reaches 60 s, so recovery can lag up to a minute after the network returns.
- **Vivaldi "signal timed out"** was seen once while waiting for a new device to pair (not yet investigated).

## Bookmarks bar on desktop when Android Brave is set up

Reported: the bookmarks bar in desktop Brave was messed up after setting up Android Brave. Android hides the bookmarks bar while it is empty, so a joining Android browser had no bar to put the account's bar bookmarks in.

- **Old version (`0f74336e`, just before `ae158fb9`):** reproduced with `tests/android-join.test.ts` (desktop bar: News, folder Work, Mail; Android hides its empty bar). After syncing, the desktop bar was empty and everything sat in Other bookmarks, on both devices.
- **Current version:** the same test passes. The bar is unchanged and Other bookmarks holds only what was there. Fixed by `ae158fb9`, which gives a folder Chromium hides while empty a stand-in instead of moving its contents into Other bookmarks. The existing test "does not move the account toolbar bookmarks when a new browser leaves that empty folder out" covers the same rule.
- **Real run (emulator Brave Beta + a desktop Chromium driven by Playwright on the host, same server, fresh account each time):** the desktop made News, Work/Docs, Mail on its bar and Later in Other bookmarks, then Brave on Android signed in and turned on Bookmarks sync.
  - Old build (`0f74336e`): about 4 minutes after Brave enabled bookmarks, the desktop's bar became empty and News, Work/Docs, Mail and Later all sat in Other bookmarks. Reproduced.
  - Current build: Brave received the desktop bookmarks and the desktop bar stayed as it was, checked every 10 s for over 6 minutes. Fixed.
  - Brave's `bookmarks.getTree` shows only Mobile bookmarks plus the stand-in folders, so the hidden bar is the trigger.
  - The Android profile was reset (`pm clear`) between runs; that also clears Brave's "Brave extension support" flag, which has to be turned on again and the extension loaded again.

## Second round (emulator only, 2026-12-16)

Driven through the extension's own messages from an extension page over DevTools, not the UI. All passed.

- **Stay signed in:** ON, force-stop and relaunch: still unlocked. OFF, force-stop: "Locked", and unlocking with the passphrase works.
- **History:** a visit and `history.deleteUrl` in Brave reached Vivaldi and were removed there; a Vivaldi visit appeared in Brave. `history.deleteAll` in Brave did not wipe Vivaldi (not a mirrored delete).
- **Send tab offline:** with Wi-Fi and data off the send returned `queued`, and exactly one tab opened on Vivaldi once the network returned. To a locked receiver: nothing opened while locked, exactly one tab after unlock.
- **Bookmarks off then on:** same 38 bookmarks and folders, no duplicates. (Tabs-off cleanup was not tested.)
- **Conflicting edits:** Brave deleted a folder offline while Vivaldi added a bookmark inside it. Both converged: the delete applied and the new bookmark was kept (Vivaldi moved the folder to Trash and the new bookmark to the Bookmarks root).
- **Files, Vivaldi to Brave:** two back-to-back files (30000 and 50000 bytes) arrived byte-identical.
- **Large file with a network drop:** 8 MiB from Brave to Vivaldi with Wi-Fi and data off for 15 s mid-send arrived byte-identical. It is not proven that the drop landed between chunks.
- **Doze:** with the emulator forced into deep idle, a tab sent from Vivaldi opened in Brave after the device left idle and Brave came to the foreground.
- **Production-build optional permissions (Brave):** built with `UBS_SIDELOAD=1 npx wxt build` (bookmarks, history and downloads optional). Revoking all three with `permissions.remove` switched the Bookmarks and History sync settings and Receive files off by themselves. Ticking each box again granted its permission and turned the setting on; Brave on Android showed no prompt.
- **Passphrase change:** without "sign out others", Vivaldi (frozen at the time) kept working and received a tab afterwards. With "sign out others", Vivaldi was signed out when it woke (its notice said the device was removed from the account), and the old stale device entry was gone from the list.
- **Pairing:**
  - Three wrong 6-digit numbers on Brave cancelled the pairing ("Too many wrong numbers"). Vivaldi did not join; it showed "The other device cancelled, or the code expired" after about 20 s.
  - Re-paired Vivaldi from Brave with the correct number and "Replace all data" ticked. The confirmation dialog appeared; Cancel kept the form and left a local bookmark alone; OK joined. The local bookmark moved to Vivaldi's Trash.
  - The pairing code expires within about two minutes, and a stale code reports "This code has expired or is wrong".
  - A click made by script (no real tap) reports "This function must be called during a user gesture", so pairing from DevTools needs real taps for the Continue button.
- **Not run:** QR photo scan, Brave's own notification permission, Tabs-off cleanup, a Doze with the network lost.

## Log

| Date | Browsers | What ran |
| --- | --- | --- |
| 2026-12-15 | Vivaldi 8.3, Brave Beta 1.102 | Pairing, open tabs, bookmarks, send tab, send file; diagnosed the delayed tab |
| 2026-12-16 | Same, rebuilt extension (`0e104a29`) | Send-tab re-test, history, offline recovery |
| 2026-12-16 | Same | Brave → Vivaldi send tab and notification |
| 2026-12-16 | Same | Alarm wakes Vivaldi's dead worker: delivered at the next 5-minute tick |
| 2026-12-16 | Same, rebuilt extension (window-focus wake) | Brave → Vivaldi send tab with Vivaldi's worker dead: delivered in 2 s |
| 2026-12-16 | Brave Beta + desktop Chromium (Playwright) | Bookmarks bar bug: reproduced with `0f74336e`, fixed with current build |
| 2026-12-16 | Same | Second round: stay signed in, history, offline and locked send-tab, bookmarks off/on, conflicting edits, file receive, 8 MiB with drop, Doze |
| 2026-12-16 | Same | Third round: production permissions, passphrase change and revocation, pairing with wrong numbers and Replace all data |
| 2026-12-24 | Brave Beta 1.102.68, Firefox Nightly 164 | The published 0.2.0 and 0.3.0 packages and servers: update of a signed-in browser, version messages, tabs, bookmarks, history (Brave), send tab, receive file; recovery in Brave from a 125 s freeze (2 s), a force-stop (6 s with the launch), a silently dead connection (64 s) and a server restart (3 s); Firefox's 5-minute wake |
| 2026-12-24 | Vivaldi 8.3.4192.139 | The published 0.3.0: sign-in, tabs, bookmarks, history, send tab; recovery from a 110 s freeze (4 s), a dead worker on return to the foreground (3 s) and a force-stop (8 s with the launch) |
