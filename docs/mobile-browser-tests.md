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
| Notification on a received tab | Not tested | Brave needs notification permission |
| Send tab (Brave → Vivaldi) | Not tested | |
| Tab sent while the receiver is offline | Not tested | Needs one browser offline and the other online (a per-app network block) |

## Findings

- **Delayed tab delivery (fixed).** When Android froze Brave, the push reconnect hung half-made until the OS gave up (about 2.5 min), and nothing timed it out. `PushChannel` now abandons a connection that is not ready within 10 s (`connectTimeoutMs`) and retries. Re-test: the tab arrived 10 s after Brave came to the foreground.
- **Backoff while offline** reaches 60 s, so recovery can lag up to a minute after the network returns.
- **Vivaldi "signal timed out"** was seen once while waiting for a new device to pair (not yet investigated).

## Log

| Date | Browsers | What ran |
| --- | --- | --- |
| 2026-12-15 | Vivaldi 8.3, Brave Beta 1.102 | Pairing, open tabs, bookmarks, send tab, send file; diagnosed the delayed tab |
| 2026-12-16 | Same, rebuilt extension (`0e104a29`) | Send-tab re-test, history, offline recovery |
