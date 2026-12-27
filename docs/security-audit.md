# Security audit

What the server and the extension store, what was found and fixed, and how
the cryptography compares with current guidance. First audited in October 2026
at commit `ee5cd07`, followed by an OWASP ASVS / API Security Top 10 pass
(`aae85bb`), a post-quantum review (`b219225`), and a full-repo review in
December 2026 covering file transfer (`372cedf` onward), the WebSocket tunnel,
extension UI and CLI.

The end-to-end encryption holds: nothing the server stores reveals a URL,
title, bookmark, tab or device name, and every encryption path in the code
matches [crypto.md](crypto.md). The weak spots were on devices.

## What the server stores

| Stored | In the clear? | Notes |
|---|---|---|
| Tabs, history, bookmarks | Encrypted | XChaCha20-Poly1305, padded to 256 B steps (1 KiB above 4 KiB), bound to collection, ID and schema |
| Send-tab commands | Encrypted | Bound to the target device |
| Files (*files*) | Encrypted | A random key per file, carried in its command; 1 MiB chunks bound to the file and their place, unpadded; kept as files in `<database>-files/`, not in the database, and deleted once fetched |
| Device names and browsers | Encrypted | Bound to the device ID |
| Account key | Wrapped | Under the passphrase key and the recovery key |
| Passphrase, recovery key | Hashed | Argon2id of keys derived from them |
| Device tokens, invite codes, pairing join tokens | Hashed | SHA-256 of 256-bit values |
| Pairing names and login | Encrypted | Under the pairing code's secret, which stays in the URL fragment |
| Record IDs | Opaque | History: keyed HMAC of the URL. Bookmarks: random. Tabs: the device ID |
| Login, KDF salt and parameters | Plain | Needed to log in |
| Metadata | Plain | Record counts, size buckets and change times, deletion flags, expiry, device last-seen, command sender, target and time; each file's exact size, sender, target, and when it was fetched |
| Logs and metrics | Clean | Nothing per request at the default `info` level; no per-account metric labels; rate-limit IPs in memory only |

## What the extension stores

| Item | State | Notes |
|---|---|---|
| `session:accountKey` | Memory only | No content scripts, so web pages can't reach it |
| `local:persistedKey` | Encrypted | Stay signed in: AES-GCM under a non-extractable WebCrypto key |
| `local:account` | By design | Login, device token, salt, wrapped account key; a copied profile allows offline passphrase guessing against Argon2id |
| `local:sendQueue` | Encrypted | |
| `local:pendingFiles` (*files*) | Encrypted | Received file commands waiting to be fetched, still sealed, so no file key is on disk |
| `local:waitingFiles` (*files*) | Plain | Names, sizes and senders of received files waiting to be saved (Firefox for Android, failed downloads) |
| IndexedDB `ubs-files` (*files*) | Plain | Files being sent (until uploaded) with their file keys and upload progress, and received chunks, decrypted (until saved or discarded) |
| `session:shareHistory` | Memory only | Recently sent and received tabs and files |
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

## Server against OWASP ASVS and the API Security Top 10

A second pass over `crates/ubs-server` at `aae85bb`, against OWASP ASVS 5.0
level 2 (authentication, tokens, authorization, API, configuration, errors)
and the OWASP API Security Top 10 (2023). The web Top 10 mostly doesn't apply:
the server serves one static HTML page, sets no cookies (so no CSRF), and
reaches SQLite only through bound parameters.

| Check | Result |
|---|---|
| Object-level authorization (API1) | Every record, device, collection and limit query filters on the caller's `account_id`; commands on the caller's or target's device, which the send checks belongs to the account; pairing steps on the creating device or a token hash |
| Authentication (API2) | Device tokens are 256-bit, stored as SHA-256; passphrase and recovery guesses capped per login in the store, so the cap holds across servers; unknown logins take as long and get a fake salt; changing the passphrase or deleting the account needs the passphrase as well as a token |
| Property-level authorization (API3) | Requests deserialize into fixed types; nothing a client sends sets account, device or limit fields |
| Resource consumption (API4) | Body size, record, batch, command and quota limits; header and body idle timeouts; Argon2 runs capped by CPU count; per-address rate limits, per /64 and per /48 for sign-in endpoints; unauthenticated push sockets capped per address |
| Function-level authorization (API5) | Admin and store APIs on their own listeners, with tokens of 32 or more characters compared as digests |
| SSRF (API7) | The server makes no outbound requests from client input. The `web-push` branch checks endpoints against `UBS_WEB_PUSH_HOSTS`, refuses user info in URLs, and follows no redirects |
| Configuration (API8) | `X-Forwarded-For` is read only with `UBS_TRUST_PROXY`, and then its last entry; secrets hidden from `--help`; internal errors answer only `internal` |
| Dependencies | `cargo deny` and `npm audit` in CI and weekly (`aae85bb`) |

Fixed:

8. **Fixed.** Responses had no cache headers, so session tokens, wrapped keys
   and record pages could be kept in a browser's or proxy's cache. Every
   response now has `Cache-Control: no-store` and
   `X-Content-Type-Options: nosniff`, and the `/pair` help page a CSP that
   allows no scripts and no framing.

### December 2026 review (server, file transfer, extension, CLI)

9. **Fixed.** `GET /v1/collections/{name}` bounded pages only by record count
   (`max_page_size`), so a single page of 256 KiB records could buffer
   gigabytes in memory. `read_records` now streams rows and stops at a 16 MiB
   byte budget (at least one record) with a `next` cursor.
10. **Fixed.** `POST /v1/collections` validated `max_records_per_batch` per
    collection rather than across the request, and allowed unlimited collections
    in one write transaction. It is now capped at 8 collections and
    `max_records_per_batch` total records per upload.
11. **Fixed.** Aborting a file chunk upload mid-write could leave orphaned
    `.part` files uncounted by quota or disk reserve, and `put_blob_chunk` did
    not check disk space. Chunk writes now finish or clean up in a blocking task
    that survives request cancellation, `put_blob_chunk` checks disk space, and
    each blob charges at least 8 KiB.
12. **Fixed.** Silent connections and idle HTTP/2 connections were not covered
    by HTTP/1 `header_read_timeout`. `serve` now enforces a first-bytes preface
    deadline and HTTP/2 keepalive timeouts.
13. **Fixed.** `X-Forwarded-For` parsing read only the first header line
    (`HeaderMap::get`), allowing rate-limit bypass behind proxies that append a
    separate header line. It now reads the last entry of the last header line
    (`get_all`).
14. **Fixed.** `change_passphrase` and `delete_account` verified the device and
    passphrase outside the write transaction without re-checking inside it.
    Both now re-verify device existence and the verified `auth_hash` inside the
    write transaction (matching `login_add_device` and `complete_pairing`), and
    eagerly remove revoked devices' blob files.
15. **Fixed.** `POST /v1/pairing/{id}/join` checked `token_in_use` before
    validating the channel ID and join token, exposing an unauthenticated
    active-token oracle. `token_in_use` is now checked inside `join_pairing`
    only after authenticating the channel and join hash.
16. **Fixed.** Live SQLite database files (`ubs.db`, `-wal`, `-shm`, `.lock`)
    and `-files/` directories inherited the default umask (`0644`/`0755`). They
    are now restricted to owner-only (`0600`/`0700`) on Unix, matching backups.
17. **Fixed.** Pairing (`JoinFlow.join` and `requestServerAccess`) did not
    enforce `normalizeServerUrl` before contacting the server, allowing a
    public `http://` pairing link to send the join token and new device token
    in cleartext. Both now enforce HTTPS (local-network HTTP only) up front.
18. **Fixed.** The Open Tabs view loaded third-party `favIconUrl` images
    directly from remote sites; it now uses the local letter badge and the
    extension CSP restricts `img-src 'self' data: blob:`.
19. **Fixed.** The manual `Save` link for received files used the sender's MIME
    type for the extension-origin `blob:` URL and an unsanitized `download`
    attribute; it now forces `application/octet-stream` and runs
    `sanitizeFilename`. Refusing a partly downloaded file now removes its
    decrypted inbox chunks immediately, orphaned inbox chunks are pruned at
    startup, `sanitizeFilename` strips Unicode bidi/format characters,
    `PageLink` guards `href` with `isSyncableUrl`, and `clearAccountData`
    resets the in-memory history queue session key.
20. **Fixed.** The `ubs` CLI now sanitizes received filenames (including
    Windows reserved names and UTF-8 byte limits), picks unique filenames
    without overwriting or losing the server copy on filesystems without hard
    links, continues past individual file-save errors in `commands --ack`,
    strips control and bidi characters from all printed remote text, disables
    HTTP redirects, and parses server URLs with `reqwest::Url` (refusing
    userinfo and public `http://`).
21. **Fixed.** Unauthenticated WebSockets capped `max_message_size` but not
    `max_frame_size`, allowing 16 MiB frame buffering per pending socket;
    `push::ws` now sets `.max_frame_size(MAX_TUNNEL_REQUEST)`.
22. **Fixed.** In-flight write requests opened before device revocation could
    still commit if their body trickled slowly. Device-authenticated write
    transactions that carry a request body (as well as `delete_collection`,
    `ack_command`, and `delete_blob`) now re-verify device existence inside the
    write transaction, and request bodies have a total deadline (4× the idle
    timeout).
23. **Fixed.** Concurrent HTTP/2 record page reads could buffer gigabytes of
    16 MiB responses on slow-reading streams, and accounts could create
    unlimited collections. `serve` now caps HTTP/2 `max_concurrent_streams` to
    32, `get_records` enforces a 64 MiB per-account buffered-response budget
    tied to each response buffer until it is flushed and dropped (waiting up to
    2 s before returning 429), and accounts are capped at 64 collections.
24. **Fixed.** The extension's `readOn` helper in `browse.ts` followed `next`
    page cursors without checking cursor progress or a page limit; it now
    enforces cursor advancement, page size, and a 1,000-page cap.

Accepted:

- **Sign-up says whether a login is taken** (409), which prelogin and login
  are careful not to. Telling a person the name is taken is the point of the
  answer; probing is held to the sign-in rate limit, and needs a valid invite
  on invite-only servers.
- **Per-login sign-in throttling** caps failed login/recovery attempts per
  login (10/min), so someone who knows a login can temporarily block sign-in
  or recovery for that minute. This trades temporary lockout for stopping
  distributed online password guessing.
- **A device token is the whole account, short of the passphrase.** A stolen
  token can read ciphertext, upload or delete records, add another device
  (without the decryption key), and revoke the other devices, as in Firefox
  Sync. It cannot change the passphrase or delete the account, so the owner can
  sign in again and revoke any unknown devices—or change the passphrase with
  "sign out other devices" to revoke them all at once.

## Cryptography against current guidance

| Piece | UBS | Guidance | Verdict |
|---|---|---|---|
| Passphrase KDF | Argon2id m=64 MiB, t=3, p=1; refuses below 19 MiB, t=2, p=1 | OWASP minimum 19 MiB, t=2, p=1; RFC 9106 second option 64 MiB, t=3 | Exceeds |
| Login vs encryption key | HKDF split; server stores Argon2id of `auth_key` | Same split as Firefox Sync (1,000 PBKDF2 rounds) and Bitwarden | Meets |
| Record encryption | XChaCha20-Poly1305, random 24-byte nonces | libsodium's recommended AEAD; random nonces safe at any volume | Meets |
| Size hiding | Padding to buckets, after compression | Standard defence against length leaks. Each tab is compressed on its own, so none reveals another: see [crypto.md](crypto.md#records) | Meets |
| Key commitment | Poly1305 is not key-committing | Partitioning oracles need a password-derived key opening attacker ciphertexts; only the wrapped account key qualifies, and a hostile server already gets `auth_key` for offline guessing | Optional |
| Pairing | X25519 plus a 128-bit out-of-band secret, typed 6-digit code | Server can't sit in the middle without the secret | Meets |
| Quantum resistance | 256-bit symmetric keys at rest; pairing and TLS key exchange are classical | Stored data is safe; pairing and TLS can be recorded now and broken later (see [Post-quantum review](#post-quantum-review-december-2026)) | Partly |
| Rollback, withholding | Not detected | Needs freshness checks such as a signed hash tree; rare in consumer sync | Known gap |

## Post-quantum review, December 2026

NSA's December 2026 advisory tells owners and vendors of National Security
Systems to move to post-quantum cryptography now, starting with an inventory
of public-key algorithms. CNSA 2.0 binds only those systems; for UBS the
threat that matters is traffic or data recorded today and decrypted once
quantum computers exist. Reviewed at `b219225`.

| Piece | Algorithm | Against a quantum attacker |
|---|---|---|
| Records, files, wrapped account key | XChaCha20-Poly1305, 256-bit keys | Safe |
| Key derivation, record IDs, token hashes | Argon2id, HKDF/HMAC/SHA-256 | Safe |
| Account key, recovery key, device tokens | 256-bit random | Safe |
| Signatures | None in the app | Nothing to migrate |
| Pairing | X25519 and the 128-bit code secret | Falls back to the secret alone (finding 1) |
| `ubs` CLI's TLS | rustls (aws-lc-rs) | Fixed: offers `X25519MLKEM768` first (finding 2) |
| Extension's TLS | The browser, and the self-hoster's proxy | Depends on the proxy (finding 3) |
| History queue on the device | ECDH P-256 (WebCrypto) | Breakable from a copied profile (finding 4) |

1. **Pairing** (open). The key that carries the account key to a new device
   comes from `X25519 ‖ code secret`. With X25519 broken, only the 128-bit
   secret is left, and the server stores `SHA-256(join token)`, an offline test
   for guesses of it. A server that learned the secret (a code opened on a
   page it controls) and recorded the pairing gets the account key later, and
   the account key never changes. Fix: a hybrid key exchange (X25519 with
   ML-KEM-768, or X-Wing) under new pairing labels; the commitment step already
   fits a KEM.
2. **The CLI preferred classical TLS** (fixed). rustls was built without
   `prefer-post-quantum`, so it sent an X25519 key share first, and servers
   following the client's order used it. The workspace now turns the feature
   on, and a test in `ubs-cli` checks the order.
3. **Proxies** (documented). The server speaks plain http behind a proxy or
   tunnel, which decides the key exchange. [Self-hosting](self-hosting.md#post-quantum-tls)
   says which proxies offer `X25519MLKEM768` and how to check.
4. **History queue** (accepted). A copied profile plus a quantum computer opens
   the queued visits without the account key. The same profile holds the
   browser's own history in plaintext, so this adds little; revisit if pairing
   brings ML-KEM into the WASM module.

Strict CNSA 2.0 would also mean AES-256 for XChaCha20, SHA-384 for SHA-256,
ML-KEM-1024 alone and no Argon2id. None of that changes the risk above, and
NIST's civilian schedule (IR 8547: classical public-key algorithms deprecated
by 2030, disallowed after 2035) is met once finding 1 is fixed.

## Sources

- [OWASP Application Security Verification Standard](https://owasp.org/www-project-application-security-verification-standard/)
- [OWASP API Security Top 10 (2023)](https://owasp.org/API-Security/editions/2023/en/0x11-t10/)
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
- [NSA: CNSA 2.0 quantum-resistant algorithm requirements](https://www.nsa.gov/Press-Room/News-Highlights/Article/Article/3148990/nsa-releases-future-quantum-resistant-qr-algorithm-requirements-for-national-se/)
- [The Quantum Insider: NSA urges faster post-quantum migration (December 2026)](https://thequantuminsider.com/2026/12/02/nsa-faster-post-quantum-cryptography-migration/)
- [NIST IR 8547: Transition to post-quantum cryptography standards](https://csrc.nist.gov/pubs/ir/8547/ipd)
