# Privacy Policy — Universal Browser Sync

_Last updated: 2026-10-25_

Universal Browser Sync sends your data only to the sync server you choose, end-to-end encrypted. Its developer
receives nothing: there are no analytics, telemetry, ads or remote code.

- **What is synced.** Open tabs (never from private windows), the last 90 days of history and your bookmarks, each
  only if you turn it on for that device, plus the tabs and files you send to your other devices.
- **Encrypted before it leaves.** All of it is encrypted in your browser with a key that only your devices hold.
  The server stores ciphertext and can't read your URLs, titles, bookmarks, files or device names.
- **What the server does see.** Your login (an email address or a user name), how many records you have and their
  approximate sizes, the exact size of each file you send, when they change, when each device was last online, and which device sent a tab or file to
  which. It also sees the IP address you connect from, as any website does. See
  [the security audit](docs/security-audit.md) for the full list.
- **Your passphrase never leaves your browser.** The server stores a hash of a key derived from it, which lets you
  log in but not decrypt anything.
- **Which server.** You pick it when you sign in: your own, or a hosted one. Whoever runs it holds the encrypted
  data and the details above, under their own privacy policy.
- **In your browser.** Your account, settings and sync state are kept in the extension's storage. The key that
  decrypts your data is kept in memory only, unless you turn on "Stay signed in on this device". Files you send wait in
  the extension's storage until they are uploaded, and received files until they are saved; while they wait they
  are not encrypted.
- **Deleting it.** "Sign out of this device" removes the device and its data from this browser. "Delete account" in
  the settings deletes everything on the server.

Contact: open an issue at https://github.com/universal-software-org/universal-browser-sync/issues
