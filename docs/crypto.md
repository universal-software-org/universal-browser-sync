# Cryptography

All cryptography lives in `crates/ubs-crypto` and runs on the client, natively
or as WebAssembly. The server only ever holds what is described as "stored"
below.

## Keys

```text
NFKC(passphrase) ──Argon2id(salt, m=64 MiB, t=3, p=1)──► master
master ──HKDF-SHA256("ubs/v1/auth")──► auth_key      sent to the server, which stores Argon2id(auth_key)
master ──HKDF-SHA256("ubs/v1/kek")───► kek           never leaves the client
account key (AK): 32 random bytes, created at sign-up
stored: wrapped_ak = seal(kek, AK)

recovery key: 32 random bytes, shown once with a 3-byte checksum
              (SHA-256("ubs/v1/recovery-check" ‖ key)) as 14 groups of 4 base32 characters
recovery key ──HKDF("ubs/v1/recovery-kek")──► recovery kek
recovery key ──HKDF("ubs/v1/recovery-auth")─► recovery auth key   server stores Argon2id of it
stored: wrapped_ak_recovery = seal(recovery kek, AK)

AK ──HKDF("ubs/v1/coll/" ‖ name)──► 64 bytes = collection encryption key ‖ collection MAC key
```

- **Normalization.** The passphrase is normalized to Unicode NFKC before
  Argon2id, so the same characters typed composed on one system and decomposed
  on another (or in full-width forms) unlock the same account. Logins are
  lowercased and normalized the same way before the server stores them.
- **KDF algorithm.** Each account stores which KDF it uses (`alg`, today
  always `argon2id`) beside its costs, so another can be added without
  guessing which accounts use which. Clients refuse names they don't know, and
  at login any algorithm other than the current default.
- **KDF downgrade protection.** The server hands the salt and Argon2
  parameters back at login and after a passphrase change elsewhere. Every
  client creates accounts at the defaults (m=64 MiB, t=3, p=1), so clients
  refuse anything weaker (or absurdly high) wherever they take parameters from
  the server, and a malicious server cannot make passphrases cheaper to crack.
  The server only accepts new parameters down to m=19 MiB, t=2, p=1. Before
  sending an auth key derived from the stored salt and parameters (changing
  the passphrase, deleting the account), a signed-in client checks that the
  derived key unwraps its copy of the account key, so a salt the server swapped
  in fails on the device and nothing is sent.
- **Passphrase strength.** Anyone holding a copy of the server's database can
  test passphrases offline against the wrapped account key, at one Argon2id run
  per guess. New passphrases (sign-up, change, recovery) must be at least 12
  characters with at least 8 different ones, contain no part of the login or
  server name, and be 16 or more characters or mix three kinds of character.
  It's a rule of thumb with no word list, so a common password padded out can
  still pass. The client enforces it; the server never sees the passphrase.
- **Login enumeration.** For unknown logins the server returns a salt derived
  as HMAC(server secret, login) with default parameters, and verifies login
  attempts against a dummy hash, so responses and timing match real accounts.
- **Changing the passphrase** re-wraps AK; no data is re-encrypted. Recovery
  does the same after unwrapping AK with the recovery key.

## Records

Every ciphertext is an envelope `version ‖ nonce (24) ‖ XChaCha20-Poly1305(ct ‖ tag)`
with a random nonce. Records are always version 2, which first frames the plaintext as
`len (4, big-endian) ‖ data ‖ zero padding` and pads it to a multiple of 256 bytes
(1 KiB above 4 KiB), so stored sizes show only a size bucket, not the exact length of
a URL or title. Version 2 also authenticates its own version byte. Version 1
(unpadded) is for what padding wouldn't hide: the account key, which is always
32 bytes (wrapped, or sent to a new device while pairing), and file chunks,
whose size the server knows anyway (see below). Each opener refuses the other
version.

Data that takes fewer steps compressed is raw DEFLATE instead; the top bit of `len`,
still the length of the data itself, says so. Each object in the JSON is a DEFLATE
stream of its own, one after another, and each starts from the same preset dictionary
(`RECORDS` in `ubs-crypto/src/compress.rs`). So the text of one tab can't shorten
another's: compressed together, a site working with the server could have tested guesses
about the other tabs by the size of a snapshot, as in the CRIME attack. What is left is
that a size depends a little on what a page's address and title say, not only on how long
they are. For a single page's record that hides more than before, as nearly all now take
the smallest envelope.

Associated data binds the envelope to its place:

```text
AAD = "ubs/v1/rec" ‖ 0x00 ‖ len‖collection ‖ len‖record_id ‖ len‖schema_version
```

(lengths are 4-byte big-endian), so the server cannot move a record to another
ID, collection or schema version without decryption failing.

Record IDs:

- **History**: `base64url(HMAC-SHA256(collection MAC key, URL))[..22]`, so
  devices agree on IDs without the server learning URLs.
- **Bookmarks**: random 12-character GUIDs, except the roots `toolbar`,
  `other`, `mobile` and `menu`.
- **Tabs**: the device ID (which the server knows anyway), and that with the
  number of a change since the last full snapshot.

**Send-tab commands** are sealed under the `commands` collection key with the
*target* device ID as the record ID, so the server cannot redirect a command
to another device. Each carries a random ID; receivers ignore IDs they have
already handled, and commands older than 15 days or dated more than a day ahead.

**Files** are sealed under a random 32-byte key made for each file, in chunks
of 1 MiB of plaintext (an empty file is one empty chunk), each a version 1
envelope with associated data

```text
AAD = "ubs/v1/file" ‖ 0x00 ‖ len‖blob_id ‖ len‖index (4, big-endian) ‖ len‖last (1 byte)
```

so the server cannot reorder chunks, move them between files, or cut a file
short without decryption failing: only the chunk marked last may end it. The
key travels in the file's command, sealed to the target device like any
command. Chunks are not padded; the server sees each file's size.

## Device pairing

The signed-in device shows the code and the new device scans it, as Firefox
does:

1. The existing device makes an ephemeral hybrid X25519 + ML-KEM-768 key pair
   (32-byte X25519 public key ‖ 1184-byte ML-KEM-768 encapsulation key) and a
   128-bit secret. It opens a channel with its name and the account's login
   sealed under the secret, and the SHA-256 of a **join token**
   (`HKDF(secret, "ubs/v1/pair/join")`). It shows the code
   `CHANNELID.SECRET` (a channel ID from the server and the secret, both
   base32), and as a QR code the link `<server>/pair#CHANNELID.SECRET`:
   the fragment never reaches a server, and it tells the new device which
   server to use. The channel ID is two characters naming the server's cell
   (its number in base32: `AB` is `c1`), so a router can send the new
   device's requests there, then 80 random bits.
2. The new device enters the code, presents the join token (so a channel ID
   alone can't join), and sends the **SHA-256 of its hybrid public key** (a
   commitment) and its name. Only one device can join a channel.
   The existing device, seeing the commitment, sends its hybrid public key. Only
   when the new device has that does it reveal its own key, and the existing
   device checks it against the commitment. Neither key can be chosen after
   seeing the other, so a relay can't grind keys until the six-digit codes
   agree, even if it learned the code's secret.
3. Both compute
   `HKDF(salt="ubs/v1/pair", ikm=X25519(a,B) ‖ secret, info=label ‖ new_pub ‖ existing_pub)`
   for two directional base keys and a six-digit short code, binding both
   devices' full X25519 + ML-KEM-768 public keys into the short code.
   Contributory (non-low-order) X25519 shared secrets and valid ML-KEM-768
   encapsulation keys are required.
4. The new device shows the account and device it is joining and asks the user
   to confirm, then shows the short code. The user **types** it on the
   existing device, which checks it against its own and then encapsulates an
   ML-KEM-768 shared secret to the new device's encapsulation key, derives
   `HKDF(salt=base_key, ikm=ss_pq, info="ubs/v1/pair/pq-seal")`, seals AK with
   the ML-KEM ciphertext bound in AAD, and sends `ct (1088 B) ‖ envelope`.
   Three wrong codes withdraw the offer.

The server relays the public keys. Without the secret, substituted keys give
different derived keys: the sealed AK fails to open and the short codes
differ. With it (the code was opened on a page the server controls, or seen
over plain http), the commitment still leaves a substituting server only a
one-in-a-million chance per attempt of matching the codes, and three wrong
numbers withdraw the offer. The new device collects its result with the
device token it made, so knowing the channel ID is not enough to take it.

Because the code offers the account, whoever sees it can ask to join. That is
why the offer lasts two minutes, the user types the short code from the new
device rather than confirming that two codes match, and the settings page warns
against showing the code on a call or screen share.

## Keeping the extension unlocked

By default the unlocked account key lives only in `storage.session`, so closing
the browser or reloading the extension locks it. The optional "Stay signed in
on this device" setting also seals the key with AES-GCM under a non-extractable
WebCrypto key kept in IndexedDB, and stores the sealed bytes in `storage.local`.
That keeps the key out of `storage.local` in the clear and stops page and
extension code from exporting it, but it is **not** protection at rest:
"non-extractable" only limits the JavaScript API, and Chromium writes the
WebCrypto key's raw bytes into the profile's IndexedDB files. Anyone with a copy
of the profile folder (a backup, malware that can read files) can open the
sealed key, and with it everything synced. Locking, signing out and turning the
setting off delete both keys, though their bytes can linger in IndexedDB's log
files until the database is compacted.

## Crypto outside `ubs-crypto`

Two constructions in the extension use WebCrypto directly, because the WASM module needs the account key and these run without it. They are
the only crypto not in `ubs-crypto`, so they are listed here and not covered by `ubs-wasm/tests/parity.rs`.

| Where | What | Protects against |
| --- | --- | --- |
| `lib/keystore.ts` | AES-GCM under a non-extractable key in IndexedDB, wrapping the account key in `storage.local` through `lib/local-crypto.ts` (`[version, iv, ciphertext]`, base64, label `ubs/v1/local/keystore` as AAD) | Other extension or page code reading `storage.local`. **Not** a copied profile folder (see above). |
| `lib/history-queue-key.ts` | ECDH P-256 + HKDF + AES-GCM: each queued history visit is sealed to a public key whose private half is sealed under the account key; label `ubs/v1/local/history-queue` is both HKDF info and AAD | Visit URLs being readable on disk while the account key is locked, since history is queued on every visit, locked or not. |

Neither is sent to a server. Their labels are separate from the `ubs/v1/...` labels in `crates/ubs-crypto/src/labels.rs` (which lists the
Rust ones and tests that they are distinct), and the keystore's framing carries a version byte (the history queue's does not yet). The extension is pre-release, so a change to either
discards what it stored and starts again.

## What stays on the device

The extension keeps sync state in IndexedDB between syncs. None of it names a
page or a bookmark in plaintext; files on their way in or out are the
exception (the last item):

- **Bookmark merge state** (the last synced copy of every bookmark, and pulled
  changes not yet applied) is sealed like a record, under the account key's
  `local/bookmarks` collection key, with the store and GUID as the record ID.
  It is only touched while syncing, when the key is unlocked. Switching
  bookmark sync off deletes it; switching it back on is a first sync, which
  matches existing bookmarks instead of copying them.
- **The history queue** (visits and deletions waiting to upload) is written on
  every visit, also while locked, so it can't use the account key. Each entry
  is sealed to the device's own P-256 public key: ECDH with an ephemeral key
  made once per background lifetime, HKDF-SHA256, AES-256-GCM, all WebCrypto.
  The private key is stored sealed under the account key, so only an unlocked
  device reads the queue. Switching history sync off empties the queue.
- **The history mirror and Chrome's synthetic visits** are keyed by record ID
  (the HMAC of the URL) and hold only visit times.
- **The last tabs upload** is kept as a SHA-256, only to skip unchanged
  uploads. The tabs themselves, to work out what changed, are kept in session
  storage, which is in memory only.
- **Files in transit** are kept in plaintext, in the `ubs-files` IndexedDB
  database: a file chosen to send waits in the outbox until it is uploaded,
  with its file key and how far its upload got, so that a send cut off can
  carry on (the key opens only that file, which sits beside it anyway), and a received file's chunks wait in the inbox, decrypted, until it is
  saved. Where the extension can't save it (Firefox for Android, or a failed
  download) they wait there until the user saves or discards the file, and
  their names are listed in `local:waitingFiles`. The file itself, once
  saved, is an ordinary download.

Locked, or without "stay signed in" after a restart, a copied profile shows
none of this except files in transit. With "stay signed in", a copied profile shows all of it (see
above). The browser's own history and bookmarks are stored in the
profile in plaintext regardless.

## What a malicious server can still do

Each ciphertext is bound to its place, but not to a version. A server that
turns hostile can withhold records, serve an older version of a record, or
hide a deletion; it cannot forge or alter content. Devices do not detect
this.

It can also make a device re-read a collection from the start. Bookmarks guard
against the worst outcome: a full listing that lacks all, or most (10 or
more, over half), of the bookmarks a device has synced does not delete them
locally; they are kept and uploaded again. The same rule means a genuine
deletion of most bookmarks at once is brought back by any device that re-reads
everything. Records the server lists as deleted are always applied.

It can try to keep a device busy, which the client limits rather than
prevents. Response bodies are read up to a cap per kind of request (64 MiB for
a page of records, 16 MiB for waiting commands, a sealed 1 MiB chunk for a file
chunk, 4 MiB for anything else) and refused past it, so an endless reply can't
exhaust memory. A pull stops with an error on a page holding more records than
asked for, on a cursor that doesn't advance, after three restarts (a restore or
forgotten tombstones) or after 10,000 pages. Push messages over the WebSocket
are not capped.

## Device names

Each device's name and browser, and whether it accepts files, are one small JSON object, sealed with the
`devices` collection key using the device's ID as the record ID, so a blob cannot
be moved to another device. A device registers first (the server issues the ID)
and then sets its own details once it holds the account key; until then it is
listed as unnamed. Any device in the account can rename any other.

While a device is being added, the new device doesn't hold the account key yet, so
both sides seal their details under a key derived from the pairing code's secret
(`HKDF(secret, "ubs/v1/pair/device-info")`, with the sealing side's role as
associated data so one side's blob can't pass for the other's). Each device can
show the other's name, and the new device the account's login; the server reads
neither.

The new device also makes its own device token and sends only the SHA-256 of
its secret, so the server never holds a token for it, not even briefly.

## What the server knows

Login names; each device's last-seen time (to within five minutes); how many
records of each collection exist, their size bucket, and when they changed; tab
record IDs (= device IDs), how many changes followed each device's last full
tabs snapshot and the size bucket of each; command timing; which device sends a file to which,
its exact size, and when it was fetched. Account, device and command IDs are
random, so they do not reveal when they were created. History expiry is a flat
window from upload time, so it does not reveal when a page was last visited.

It does not know passphrases, the account key, any URL, title, bookmark or tab
content, or any device's name or browser. Those are stored sealed under the
account key (see [Device names](#device-names)) and the device token is stored
only as a hash.
