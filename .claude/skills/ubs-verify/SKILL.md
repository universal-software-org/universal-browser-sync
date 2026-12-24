---
name: ubs-verify
description: Check a change to universal-browser-sync's sync code against its verification: the exhaustive sync-loop model, the extension's fast-check property tests and the server's model tests. Use when a change touches extension/src/sync, extension/src/collections, extension/src/background, or the server's records, blobs, commands, devices, push, pairing or account-move code.
---

# Verifying sync in universal-browser-sync

**Promise checked:** two or more devices that sync one account end up holding exactly what the server holds, and nothing a user kept is lost, even when a sync is stopped partway, a response is lost, tombstones are purged, or the server is restored from a backup. A break means silently missing bookmarks, history, tabs or files.

**Last confirmed against the code at commit `1cba56dd`.** Run `git diff --stat 1cba56dd -- <paths in the table>`. If anything listed there changed since, read the diff against the matching check before trusting a pass. Move this commit forward only after you have confirmed the check still describes the code at the new commit.

## 1. Decide what to run

| You changed | Run |
|---|---|
| `extension/src/sync/engine.ts`, cursors, restore or purge handling | A, B, C, D |
| `extension/src/sync/{offers,together}.ts` (changes the push channel brings, uploads sent together) | B (offers), C |
| `extension/src/background/{push,keepalive}.ts`, `extension/src/api/tunnel.ts`, `crates/ubs-server/src/{push,tunnel}.rs` | C (`traffic`, `push`), D, E |
| `extension/src/collections/bookmarks.ts`, `extension/src/lib/bookmark-store.ts` | A, B (bookmarks), C |
| `extension/src/collections/{history,tabs,tabs-delta}.ts`, `extension/src/lib/history-*.ts` | B (that collection), C |
| `extension/src/background/sync.ts` (`checkFirst`, `uploadFirst`, forgetting, move and revocation handling) | B, C, E |
| `extension/src/sync/{commands,files,send-queue,share-history,chunk-transfer,filename}.ts`, `extension/src/lib/{file-store,share-status,device-meta}.ts` | B (send-tab, files, share-history, parsers), C |
| `extension/src/api/client.ts`, `extension/src/crypto`, `crates/ubs-wasm` | C (run `npm test` so the wasm rebuilds), D |
| Server code: `crates/ubs-server/src`, `crates/ubs-store-proto/src` (`rules.rs`, `wire.rs`, `export.rs`), `crates/ubs-proto` | A (if records, restore or purge), C, D |
| Options, popup, background wiring you can see in a browser | E |
| Any change at all | F |

## 2. The checks

**A. Exhaustive sync-loop model (Quint + TLA+/TLC)** (every ordering of two devices up to a bound, plus temporal liveness and 5/5 safeguard mutation checks):
`bash scripts/verify-sync-model.sh`
It verifies [docs/models/sync_model.qnt](docs/models/sync_model.qnt) in TLC:
- `sync_model`: complete state-space check (`0 states left on queue`) of `inv_converged` and `inv_no_loss` for `SyncEngine.pull`/`push` and bookmark merge (`staged`, `mirror`, `reconcile`, `forgetRemote`) against server storage, purges, and backup restores.
- `sync_model_liveness`: complete state-space check of temporal liveness (`liveness_no_stuck_sync` — no deadlock, infinite restart loop, or infinite 412 loop under weak fairness).
- 5/5 automated safeguard mutation checks (`sync_model_without_discard`, `sync_model_without_read_before`, `sync_model_without_restart_unfinished`, `sync_model_without_restore_detection`, `sync_model_without_purge_detection`) that must all fail TLC.
- **Real-code trace conformance:** `extension/tests/sync-model.conformance.test.ts` (part of `npm test`) replays Quint MBT ITF traces (`docs/models/traces/`, regenerated via `node scripts/generate-sync-traces.mjs`) step-by-step against the real `SyncEngine` (`extension/src/sync/engine.ts`) with real WASM encryption, asserting exact state conformance across all 14 protocol actions.

**B. Property tests on the real extension code** (from `extension/`, `export PATH="$HOME/.cargo/bin:$PATH"` first because the server builds with cargo):
`npx vitest run property` (the default run count differs per file: 100 for most, 300 for parsers, 1000 for share-history; about a minute).
The default is a smoke check: with the first-sync bookmark bug put back (`setFirstSync(false)` at the end of `applyStaged`), the default run passes and only `tests/bookmarks.test.ts` (check C) fails. Properties found four real extension bugs only at about 1500 runs, so after a change to the engine or a collection soak that file (about 10 minutes for 1500). More runs: `UBS_PROPERTY_RUNS=1500 npx vitest run tests/<name>.property.test.ts`. Files: bookmarks, files, history, offers, parsers, send-tab, share-history, tabs. A soak that passes says little if random plans rarely get to the code in question (`tabs` once made 171 changes in 1000 runs, and missed a bug that lost them): when adding a path, count how often a case reaches it, and expect more than zero at the end. A failure prints a seed: replay with `UBS_PROPERTY_SEED=… npx vitest run tests/<file> -t "<test name>"` (the `-t` matters, the seed applies to one test). Bookmarks, files, history, parsers and send-tab also take `UBS_PROPERTY_PATH=…` to replay just the failing path; tabs and share-history do not read it.

**C. Whole extension suite:** `npm test` in `extension/` (it rebuilds the wasm first; bare `npx vitest run` can test a stale one), plus `npx tsc --noEmit`, `npx biome check .` (formatting only: its linter is off) and `npm run lint` (oxlint).

**D. Server model tests** (random walks against a plain model; from the repo root with the same PATH):
`cargo test -p ubs-server --release --test api -- model a_moved_account`
The name filter matches the seven `*_match_a_model` tests (`records`, `blobs`, `command_queues`, `devices`, `passphrases`, `pushes`, `pairing_channels`) and `a_moved_account_keeps_everything` (the filter must name it, `model` alone skips it). For storage code also run `cargo test --workspace --release` (it includes `usage_matches_what_is_stored` and the store conformance tests). `UBS_FUZZ_CASES` (default 40) and `UBS_FUZZ_SEED` change the walk; `UBS_TEST_STORE=remote` runs through the remote store. Passphrase walks are slow (argon2): keep them under 400 cases. Then `cargo clippy --workspace --all-targets --release -- -D warnings`.

**E. Browser:** `npm run test:e2e` in `extension/` (about a minute; one test is skipped unless `UBS_E2E_BIG_MIB` is set).

**F. Spec lock** (always, instant): `python3 scripts/check-spec-lock.py`. `docs/models/sync_model.qnt` is a locked spec: it fails if the file differs from the version recorded in `docs/models/spec.lock`. Never edit the model to get a pass and never run `--update` yourself; report the change and let the user review it, then they run `python3 scripts/check-spec-lock.py --update` and commit the lock with the spec.

## 3. Reading a failure

- **Model A fails:** it prints the shortest sequence of steps (for example "A restarts its pull, B reads a page, A uploads r0=1 …"). Replay those steps by hand against `engine.ts`. If the real code can do them, it is a real bug: fix the code first, with a failing test (see `tests/bookmarks.test.ts` for how the first-sync bugs were pinned). If the code cannot, the model is wrong: fix the model and say why.
- **Property test fails:** replay with the printed seed, shrink is already applied. Decide whether the test's model of the rule or the code is wrong. Do not loosen an assertion to pass; if a reach counter fails ("never ran"), the walk went vacuous: bias the steps, don't drop the check.
- **Never** weaken a property, bound or assertion to make a run pass. Report it as a finding.

## 4. Changing behaviour on purpose

Update the check that describes it in the same change: the model in `docs/models/sync_model.qnt` (and regenerate ITF traces with `node scripts/generate-sync-traces.mjs`) for engine rules, the matching property test for collection and command rules, the server model in `crates/ubs-server/tests/api.rs` for server rules. Show each changed check failing on a broken variant (remove the new rule, rerun, see red, restore). Then move the commit above.

## 5. What this does not cover

Bounds: two devices, two ids, small value sets, a merge is atomic (its interior is left to the bookmarks property test), timestamps never repeat or go back. Not verified: the real browser APIs (a fake browser stands in), Firefox for Android, a real store install, the Chrome Web Store build, network behaviour beyond the e2e proxy test, incognito windows in a browser.
