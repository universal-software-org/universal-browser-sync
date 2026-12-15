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
| `extension/src/sync/engine.ts`, cursors, restore or purge handling | A, B, C |
| `extension/src/collections/{bookmarks,history,tabs}.ts` | B (that collection), C |
| `extension/src/sync/{commands,files,send-queue,share-history,chunk-transfer}.ts` | B (send-tab, files, share-history), C |
| Server records, blobs, commands, devices, passphrases, push, pairing, moves (`crates/ubs-server/src`) | D |
| Playwright-visible behaviour (options, popup, background wiring) | E |

## 2. The checks

**A. Exhaustive sync-loop model** (every ordering of two devices up to a bound, about 40 s):
`python3 docs/models/sync_model.py`
It models `SyncEngine.pull`/`push` in `extension/src/sync/engine.ts` and the merge steps of `extension/src/collections/bookmarks.ts` (`applyStaged`, `reconcile`, `forgetRemote`, `collectOutgoing`, `onUploaded`) against the server's record storage. It checks `converged` and `no-loss`. It does **not** read the TypeScript: if you change how the engine behaves, the model must be changed to match, or the pass means nothing. Each `--without-…` flag removes one safeguard and must make the run fail (`--without-discard`, `--without-read-before`, `--without-restart-unfinished` with `--edits 3`, `--without-restore-detection`, `--without-purge-detection`); run the one for any safeguard you touched. Bigger bound: `--edits 4 --max-states 20000000` (about 7 minutes).

**B. Property tests on the real extension code** (from `extension/`, `export PATH="$HOME/.cargo/bin:$PATH"` first because the server builds with cargo):
`npx vitest run property` (default 20 runs per property, about a minute).
The default is a smoke check: with the first-sync bookmark bug put back (`setFirstSync(false)` at the end of `applyStaged`), the default run passes and only `tests/bookmarks.test.ts` (check C) fails. Properties found three real extension bugs only at about 1500 runs, so after a change to the engine or a collection soak that file (about 10 minutes for 1500). More runs: `UBS_PROPERTY_RUNS=1500 npx vitest run tests/<name>.property.test.ts`. Files: bookmarks, files, history, parsers, send-tab, share-history, tabs. A failure prints a seed and path: replay with `UBS_PROPERTY_SEED=… UBS_PROPERTY_PATH=… npx vitest run tests/<file> -t "<test name>"` (the `-t` matters, the seed applies to one test).

**C. Whole extension suite:** `npx vitest run` in `extension/`, plus `npx tsc --noEmit` and `npx biome check .`.

**D. Server model tests** (random walks against a plain model; from the repo root with the same PATH):
`cargo test -p ubs-server --release --test api -- model`
The seven are `records_match_a_model`, `blobs_…`, `command_queues_…`, `devices_…`, `passphrases_…`, `pushes_…`, `pairing_channels_…`, plus `a_moved_account_keeps_everything`. `UBS_FUZZ_CASES` (default 40) and `UBS_FUZZ_SEED` change the walk; `UBS_TEST_STORE=remote` runs through the remote store. Passphrase walks are slow (argon2): keep them under 400 cases. Then `cargo clippy --workspace --all-targets --release -- -D warnings`.

**E. Browser:** `npm run test:e2e` in `extension/` (about a minute; one test is skipped unless `UBS_E2E_BIG_MIB` is set).

**F. Spec lock** (always, instant): `python3 scripts/check-spec-lock.py`. `docs/models/sync_model.py` is a locked spec: it fails if the file differs from the version recorded in `docs/models/spec.lock`. Never edit the model to get a pass and never run `--update` yourself; report the change and let the user review it, then they run `python3 scripts/check-spec-lock.py --update` and commit the lock with the spec.

## 3. Reading a failure

- **Model A fails:** it prints the shortest sequence of steps (for example "A restarts its pull, B reads a page, A uploads r0=1 …"). Replay those steps by hand against `engine.ts`. If the real code can do them, it is a real bug: fix the code first, with a failing test (see `tests/bookmarks.test.ts` for how the first-sync bugs were pinned). If the code cannot, the model is wrong: fix the model and say why.
- **Property test fails:** replay with the printed seed, shrink is already applied. Decide whether the test's model of the rule or the code is wrong. Do not loosen an assertion to pass; if a reach counter fails ("never ran"), the walk went vacuous: bias the steps, don't drop the check.
- **Never** weaken a property, bound or assertion to make a run pass. Report it as a finding.

## 4. Changing behaviour on purpose

Update the check that describes it in the same change: the model in `docs/models/sync_model.py` for engine rules, the matching property test for collection and command rules, the server model in `crates/ubs-server/tests/api.rs` for server rules. Show each changed check failing on a broken variant (remove the new rule, rerun, see red, restore). Then move the commit above.

## 5. What this does not cover

Bounds: two devices, two ids, small value sets, a merge is atomic (its interior is left to the bookmarks property test), timestamps never repeat or go back. Not verified: the real browser APIs (a fake browser stands in), Firefox for Android, a real store install, the Chrome Web Store build, network behaviour beyond the e2e proxy test, incognito windows in a browser.
