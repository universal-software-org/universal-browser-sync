# Security audit, October 2026

What the server and the extension store, what was found and fixed, and how
the cryptography compares with current guidance. Audited at commit `ee5cd07`;
the extension's on-disk state was sealed afterwards (see findings 2 to 4).

The end-to-end encryption holds: nothing the server stores reveals a URL,
title, bookmark, tab or device name, and every encryption path in the code
matches [crypto.md](crypto.md). The weak spots were on devices.

## What the server stores

| Stored | In the clear? | Notes |
|---|---|---|
| Tabs, history, bookmarks | Encrypted | XChaCha20-Poly1305, padded to 256 B steps (1 KiB above 4 KiB), bound to collection, ID and schema |
| Send-tab commands | Encrypted | Bound to the target device |
| Device names and browsers | Encrypted | Bound to the device ID |
| Account key | Wrapped | Under the passphrase key and the recovery key |
| Passphrase, recovery key | Hashed | Argon2id of keys derived from them |
| Device tokens, invite codes, pairing join tokens | Hashed | SHA-256 of 256-bit values |
| Pairing names and login | Encrypted | Under the pairing code's secret, which stays in the URL fragment |
| Record IDs | Opaque | History: keyed HMAC of the URL. Bookmarks: random. Tabs: the device ID |
| Login, KDF salt and parameters | Plain | Needed to log in |
| Metadata | Plain | Record counts, size buckets and change times, deletion flags, expiry, device last-seen, command sender, target and time |
| Logs and metrics | Clean | Nothing per request at the default `info` level; no per-account metric labels; rate-limit IPs in memory only |

## What the extension stores

| Item | State | Notes |
|---|---|---|
| `session:accountKey` | Memory only | No content scripts, so web pages can't reach it |
| `local:persistedKey` | Encrypted | Stay signed in: AES-GCM under a non-extractable WebCrypto key |
| `local:account` | By design | Login, device token, salt, wrapped account key; a copied profile allows offline passphrase guessing against Argon2id |
| `local:sendQueue` | Encrypted | |
| `local:devices` | Decrypted | Device names and browsers |
| `local:lastTabsUpload` | Hashed | SHA-256 of this device's last tabs snapshot |
| `local:historyQueueKey` | Public key, sealed private key | Opens the history queue; the private key needs the account key |
| IndexedDB `bookmarkMirror`, `bookmarkStaged` | Sealed | Under the account key; deleted when Bookmarks is switched off |
| IndexedDB `historyDirty` | Sealed | To the device's public key, so visits queue while locked; emptied when History is switched off |
| IndexedDB `historyMirror`, `historySynthetic` | Times only | Keyed by record ID; the mirror is emptied when History is switched off |
| IndexedDB `bookmarkMap` | Plain | Sync GUID to the browser's bookmark ID; no titles or URLs; deleted when Bookmarks is switched off |
| Open tabs, History, Bookmarks views | Memory only | Cleared on lock; a test checks nothing reaches storage |

See "What stays on the device" in [crypto.md](crypto.md). The browser's own
history and bookmarks are stored in the profile in plaintext regardless.

## Findings

None of these let the server read anything.

1. **Fixed (`ee5cd07`).** The CLI wrote its session file, which holds the
   unlocked account key, with the default mode. It is now owner-only.
2. **Fixed.** Installs from before October 24 kept other devices' tabs
   decrypted in `local:remoteTabs`. The extension now deletes it at startup.
3. **Fixed.** `local:lastTabsUpload` kept the full snapshot to skip unchanged
   uploads; it now keeps a SHA-256.
4. **Fixed.** The IndexedDB copies of history and bookmarks were plaintext
   and outlived switching a collection off. Bookmark state and the history
   queue are now sealed, the history stores are keyed by record ID, and
   switching History off empties its queue and mirror.
5. **Fixed (`ee5cd07`).** A history record the browser refused was logged
   with its URL; it is now logged by record ID.
6. **Fixed (`ee5cd07`).** A removed device's tabs snapshot stayed on the
   server until it expired after three weeks. Revocation now deletes it.
7. **Fixed.** A copy of the server allows offline passphrase guessing, and
   sign-up only required 10 characters, so `Summer2024!` was accepted. New
   passphrases now need 12 characters, 8 of them different, no part of the
   login or server name, and either 16 characters or three kinds of
   character. With no word list, padded common passwords can still pass.

## Cryptography against current guidance

| Piece | UBS | Guidance | Verdict |
|---|---|---|---|
| Passphrase KDF | Argon2id m=64 MiB, t=3, p=1; refuses below 19 MiB, t=2, p=1 | OWASP minimum 19 MiB, t=2, p=1; RFC 9106 second option 64 MiB, t=3 | Exceeds |
| Login vs encryption key | HKDF split; server stores Argon2id of `auth_key` | Same split as Firefox Sync (1,000 PBKDF2 rounds) and Bitwarden | Meets |
| Record encryption | XChaCha20-Poly1305, random 24-byte nonces | libsodium's recommended AEAD; random nonces safe at any volume | Meets |
| Size hiding | Padding to buckets | Standard defence against length leaks | Meets |
| Key commitment | Poly1305 is not key-committing | Partitioning oracles need a password-derived key opening attacker ciphertexts; only the wrapped account key qualifies, and a hostile server already gets `auth_key` for offline guessing | Optional |
| Pairing | X25519 plus a 128-bit out-of-band secret, typed 6-digit code | Server can't sit in the middle without the secret | Meets |
| Quantum resistance | 256-bit symmetric keys; pairing secret never sent | Stored data is safe; exposure is TLS to the server | Meets |
| Rollback, withholding | Not detected | Needs freshness checks such as a signed hash tree; rare in consumer sync | Known gap |

## Sources

- [OWASP Password Storage Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html)
- [argon2-cffi: Choosing parameters (RFC 9106 profiles)](https://argon2-cffi.readthedocs.io/en/latest/parameters.html)
- [Bitwarden: KDF algorithms](https://bitwarden.com/help/kdf-algorithms/)
- [libsodium: AEAD constructions](https://doc.libsodium.org/secret-key_cryptography/aead)
- [IETF draft: XChaCha20-Poly1305](https://datatracker.ietf.org/doc/html/draft-arciszewski-xchacha-00)
- [Len, Grubbs, Ristenpart: Partitioning Oracle Attacks](https://usenix.org/conference/usenixsecurity21/presentation/len)
- [IETF draft: TLS keyshare recommendations](https://ftp.kaist.ac.kr/ietf/draft-westerbaan-tls-keyshare-recommendations-02.html)
- [Mozilla: How we built Firefox Sync](https://hacks.mozilla.org/2018/11/firefox-sync-privacy/)
- [E2EE for enterprise content applications (rollback and freshness)](https://arxiv.org/pdf/2006.01264)
- [E2EE cloud storage under a malicious server (CCS 2024)](https://eprint.iacr.org/2024/1616)
