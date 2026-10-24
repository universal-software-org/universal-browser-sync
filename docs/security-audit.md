# Security audit, October 2026

What the server and the extension store, what was found and fixed, and how
the cryptography compares with current guidance. Audited at commit `ee5cd07`.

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
| `local:lastTabsUpload` | Plain | This device's last tabs snapshot, until sign-out |
| IndexedDB `bookmarkMirror`, `bookmarkStaged` | Plain | Kept after Bookmarks is switched off, until sign-out |
| IndexedDB `historyDirty`, `historySynthetic` | Plain | Same lifetime |
| Open tabs, History, Bookmarks views | Memory only | Cleared on lock; a test checks nothing reaches storage |

Synced history and bookmarks also live unencrypted in the browser's own
history and bookmarks, so the extension's copies matter mostly once a
collection is off or the data is deleted from the browser.

## Findings

None of these let the server read anything.

1. **Fixed (`ee5cd07`).** The CLI wrote its session file, which holds the
   unlocked account key, with the default mode. It is now owner-only.
2. **Open.** Installs from before October 24 keep other devices' tabs
   decrypted in `local:remoteTabs` until sign-out. Current code no longer uses
   it; removing it at startup is one line.
3. **Open.** `local:lastTabsUpload` keeps the full snapshot only to skip
   unchanged uploads; a SHA-256 would do.
4. **Open.** Switching History or Bookmarks off leaves their IndexedDB copies
   until sign-out.
5. **Fixed (`ee5cd07`).** A history record the browser refused was logged
   with its URL; it is now logged by record ID.
6. **Fixed (`ee5cd07`).** A removed device's tabs snapshot stayed on the
   server until it expired after three weeks. Revocation now deletes it.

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
