#!/usr/bin/env python3
"""Exhaustive model check of the sync loop: every ordering of a few devices' actions.

Models `extension/src/sync/engine.ts` against the server's record storage, with pages and upload
batches of one record, and a collection that merges as bookmarks do (`staged`, `mirror`,
`reconcile`, `forgetRemote`). Devices edit, sync, are stopped partway and lose upload responses;
the server purges tombstones and is restored from a backup.

Checked in every reachable state:
  converged  A device that is idle, has read to the server's latest write and has nothing to
             upload holds exactly what the server holds.
  no-loss    No device removes a record that nobody deleted.

Assumes: timestamps never repeat or go back, even across a restore; a merge is atomic (stopping
inside one is left to extension/tests/bookmarks.property.test.ts); no purge happens while a sync
is running, since a tombstone is 90 days old before it goes.

    python3 docs/models/sync_model.py              # default bounds, about 40 seconds
    python3 docs/models/sync_model.py --edits 4 --max-states 20000000    # about 7 minutes

Each --without flag takes one safeguard out of the modelled engine, and the check then fails:
  --without-discard             keep staged records when a pull from the start begins: a record
                                the server no longer has is merged back and never leaves
  --without-read-before         forget how far was read across a pull from the start: a restore
                                goes unnoticed and records it lost are deleted locally
  --without-restart-unfinished  carry on when the epoch changes during an unfinished pull: an
                                older record the restore brought back is skipped (needs --edits 3)
  --without-restore-detection, --without-purge-detection
"""

import argparse
import sys
import time
from collections import deque
from typing import NamedTuple, Optional

IDS = (0, 1)
VALUES = (1, 2)
GONE = 0  # no record here: absent locally, or a tombstone on the server


class Cursor(NamedTuple):
    since: int
    last: int
    complete: bool
    full: bool
    epoch: int  # 0: not known yet
    read_before: int = 0  # how far was read before this pull from the start


class Device(NamedTuple):
    local: tuple  # per id: GONE or a value
    mirror: tuple  # per id: GONE (not mirrored) or the value last known on the server
    staged: tuple  # per id: None, GONE (deletion) or a value
    cursor: Optional[Cursor]
    phase: str  # idle | pull | collect | upload
    live: frozenset
    deleted: frozenset
    outbox: tuple  # ((id, value), ...) still to upload


class Server(NamedTuple):
    recs: tuple  # per id: None or (modified, value)
    last: int
    purged: int
    restored: int
    epoch: int


class State(NamedTuple):
    devices: tuple
    server: Server
    backup: Optional[tuple]  # (recs, last, purged)
    created: frozenset
    user_deleted: frozenset
    budget: tuple  # edits, interruptions, purges, backups, restores


def put(t, i, v):
    return t[:i] + (v,) + t[i + 1 :]


def from_start(epoch, read_before=0):
    return Cursor(0, 0, False, True, epoch, read_before)


def read_up_to(c):
    return c.last if c.complete else c.since


def most_read(c):
    return max(read_up_to(c), c.read_before)


def idle(d, **changes):
    return d._replace(phase="idle", live=frozenset(), deleted=frozenset(), outbox=(), **changes)


def begin_pull(d, opts):
    """The top of `pull()`: a fresh cursor starts over, keeping its epoch."""
    c = d.cursor or from_start(0)
    staged = d.staged
    if c.full or c.since == 0:
        if not opts.without_discard:
            staged = (None,) * len(IDS)
        c = from_start(c.epoch, 0 if opts.without_read_before else most_read(c))
    # The reset is only in memory: it is persisted when a page is, so it travels with the phase.
    return d._replace(phase="pull", staged=staged, live=frozenset(), deleted=frozenset(), outbox=()), c


class Model:
    def __init__(self, opts):
        self.opts = opts

    def initial(self):
        n = len(IDS)
        device = Device((GONE,) * n, (GONE,) * n, (None,) * n, None, "idle", frozenset(), frozenset(), ())
        o = self.opts
        return State(
            (device,) * o.devices,
            Server((None,) * n, 0, 0, 0, 1),
            None,
            frozenset(),
            frozenset(),
            (o.edits, o.interrupts, o.purges, o.restores, o.restores),
        )

    # ---- the engine ----

    def pull_page(self, s, d):
        """One request of `pull()`: maybe a restart, else a page applied and the cursor saved.
        `outbox` carries the in-memory cursor between pages."""
        srv = s.server
        c = d.outbox[0]
        read_before = 0 if self.opts.without_read_before else most_read(c)
        lost_epoch = c.epoch != 0 and c.epoch != srv.epoch
        if lost_epoch:
            lost = most_read(c) > srv.restored and not self.opts.without_restore_detection
            nxt = from_start(srv.epoch) if lost else c._replace(epoch=srv.epoch)
            # A restored server can hold, behind the cursor, a record this pull never read.
            if not lost and not c.complete and c.since and not self.opts.without_restart_unfinished:
                nxt = from_start(srv.epoch, read_before)
            return self.restart(d, nxt, forget=lost)
        if not c.full and c.epoch != 0 and srv.last < read_up_to(c):
            return self.restart(d, from_start(srv.epoch), forget=True)
        if not c.full and srv.purged > read_up_to(c) and not self.opts.without_purge_detection:
            return self.restart(d, from_start(srv.epoch, read_before), forget=False)

        page = sorted((r[0], i, r[1]) for i, r in enumerate(srv.recs) if r is not None and r[0] > c.since)
        more = len(page) > 1
        live, deleted, staged = d.live, d.deleted, d.staged
        if page:
            _, i, v = page[0]
            if v == GONE:
                deleted |= {i}
            else:
                live |= {i}
            staged = put(staged, i, v)
        mirror = d.mirror
        if not more and c.full:
            missing = [i for i in IDS if mirror[i] != GONE and i not in live and i not in deleted]
            mirrored = sum(1 for i in IDS if mirror[i] != GONE)
            if missing and len(missing) == mirrored:  # the mass-deletion guard
                for i in missing:
                    mirror = put(mirror, i, GONE)
            else:
                for i in missing:
                    staged = put(staged, i, GONE)
        if more:
            nxt = Cursor(page[0][0], srv.last, False, c.full, srv.epoch, c.read_before)
        else:
            nxt = Cursor(page[0][0] if page else c.since, srv.last, True, False, srv.epoch)
        return d._replace(
            staged=staged,
            mirror=mirror,
            cursor=nxt,
            live=live,
            deleted=deleted,
            phase="pull" if more else "collect",
            outbox=(nxt,) if more else (),
        )

    def restart(self, d, cursor, forget):
        mirror = (GONE,) * len(IDS) if forget else d.mirror
        staged = d.staged
        if cursor.since == 0 and not self.opts.without_discard:  # starting over, not carrying on
            staged = (None,) * len(IDS)
        return d._replace(cursor=cursor, mirror=mirror, staged=staged, outbox=(cursor,))

    def collect(self, d, user_deleted):
        """`applyStaged` then `diff`. Returns the device and whether it removed a record unasked."""
        local, mirror, lost = d.local, d.mirror, False
        for i in IDS:
            inc = d.staged[i]
            if inc is None:
                continue
            here, was = local[i], mirror[i]
            if inc == GONE:
                if here == was:
                    if here != GONE and i not in user_deleted:
                        lost = True
                    local = put(local, i, GONE)
            elif here == was or (here == GONE and inc != was):
                local = put(local, i, inc)
            mirror = put(mirror, i, inc)
        out = tuple((i, local[i]) for i in IDS if local[i] != mirror[i])
        d = d._replace(local=local, mirror=mirror, staged=(None,) * len(IDS))
        if not out:
            return idle(d), lost
        return d._replace(phase="upload", outbox=out, live=frozenset(), deleted=frozenset()), lost

    def write(self, s, i, v):
        ts = latest(s) + 1
        return s.server._replace(recs=put(s.server.recs, i, (ts, v)), last=ts), ts

    # ---- actions ----

    def successors(self, s):
        """Yields (description, next state, violation or None)."""
        edits, interrupts, purges, backups, restores = s.budget
        srv = s.server

        def dev(n, d, **changes):
            return s._replace(devices=put(s.devices, n, d), **changes)

        for n, d in enumerate(s.devices):
            name = "ABC"[n]
            if edits:
                spend = (edits - 1, interrupts, purges, backups, restores)
                for i in IDS:
                    if i not in s.created:
                        # Records are interchangeable: create them in order.
                        if all(j in s.created for j in IDS if j < i):
                            yield (
                                f"{name} creates r{i}",
                                dev(n, d._replace(local=put(d.local, i, 1)), created=s.created | {i}, budget=spend),
                                None,
                            )
                    elif d.local[i] != GONE:
                        other = VALUES[1] if d.local[i] == VALUES[0] else VALUES[0]
                        yield (f"{name} edits r{i}", dev(n, d._replace(local=put(d.local, i, other)), budget=spend), None)
                        yield (
                            f"{name} deletes r{i}",
                            dev(n, d._replace(local=put(d.local, i, GONE)), user_deleted=s.user_deleted | {i}, budget=spend),
                            None,
                        )
            if d.phase == "idle":
                started, c = begin_pull(d, self.opts)
                yield (f"{name} starts a sync", dev(n, started._replace(outbox=(c,))), None)
                if d.cursor and d.cursor.complete:
                    nxt, lost = self.collect(d, s.user_deleted)
                    yield (f"{name} syncs, uploading first", dev(n, nxt), "no-loss" if lost else None)
                continue

            if interrupts:
                spend = (edits, interrupts - 1, purges, backups, restores)
                yield (f"{name} is stopped", dev(n, idle(d), budget=spend), None)

            if d.phase == "pull":
                nxt = self.pull_page(s, d)
                what = "restarts its pull" if nxt.outbox and nxt.outbox[0].since == 0 else "reads a page"
                yield (f"{name} {what}", dev(n, nxt), None)
            elif d.phase == "collect":
                nxt, lost = self.collect(d, s.user_deleted)
                yield (f"{name} merges", dev(n, nxt), "no-loss" if lost else None)
            elif d.phase == "upload":
                c = d.cursor
                if c.last != srv.last:
                    started, fresh = begin_pull(d, self.opts)
                    yield (f"{name} gets 412", dev(n, started._replace(outbox=(fresh,))), None)
                    continue
                for k, (i, v) in enumerate(d.outbox):
                    server, ts = self.write(s, i, v)
                    rest = d.outbox[:k] + d.outbox[k + 1 :]
                    done = d._replace(mirror=put(d.mirror, i, v), cursor=Cursor(ts, ts, True, False, c.epoch))
                    done = done._replace(outbox=rest) if rest else idle(done)
                    yield (f"{name} uploads r{i}={v}", dev(n, done, server=server), None)
                    if interrupts:
                        spend = (edits, interrupts - 1, purges, backups, restores)
                        yield (
                            f"{name} uploads r{i}={v} and is stopped before hearing back",
                            dev(n, idle(d), server=server, budget=spend),
                            None,
                        )

        if purges and all(d.phase == "idle" for d in s.devices):
            for cutoff in sorted(r[0] for r in srv.recs if r is not None and r[1] == GONE):
                recs = tuple(None if r and r[1] == GONE and r[0] <= cutoff else r for r in srv.recs)
                yield (
                    "server purges old tombstones",
                    s._replace(
                        server=srv._replace(recs=recs, purged=max(srv.purged, cutoff)),
                        budget=(edits, interrupts, purges - 1, backups, restores),
                    ),
                    None,
                )
        if backups:
            yield (
                "server is backed up",
                s._replace(
                    backup=(srv.recs, srv.last, srv.purged), budget=(edits, interrupts, purges, backups - 1, restores)
                ),
                None,
            )
        if restores and s.backup:
            recs, last, purged = s.backup
            yield (
                "server is restored from the backup",
                s._replace(
                    server=Server(recs, last, purged, last, srv.epoch + 1),
                    budget=(edits, interrupts, purges, backups, restores - 1),
                ),
                None,
            )

    def diverged(self, s):
        srv = s.server
        held = tuple(r[1] if r else GONE for r in srv.recs)
        for d in s.devices:
            c = d.cursor
            if (
                d.phase == "idle"
                and c is not None
                and c.complete
                and c.epoch == srv.epoch
                and c.last == srv.last
                and all(x is None for x in d.staged)
                and d.local == d.mirror
                and d.local != held
            ):
                return True
        return False


def timestamps(s):
    for r in s.server.recs:
        if r:
            yield r[0]
    yield s.server.last
    yield s.server.purged
    yield s.server.restored
    if s.backup:
        for r in s.backup[0]:
            if r:
                yield r[0]
        yield s.backup[1]
        yield s.backup[2]
    for d in s.devices:
        cursors = [d.cursor] + ([d.outbox[0]] if d.phase == "pull" else [])
        for c in cursors:
            if c:
                yield c.since
                yield c.last
                yield c.read_before


def latest(s):
    return max(timestamps(s))


def canonical(s):
    """Only the order of timestamps matters: renumber them densely, so equal situations merge."""
    rank = {t: n for n, t in enumerate(sorted(set(timestamps(s)) | {0}))}

    def rec(r):
        return r and (rank[r[0]], r[1])

    def cur(c):
        return c and c._replace(since=rank[c.since], last=rank[c.last], read_before=rank[c.read_before])

    def dev(d):
        outbox = (cur(d.outbox[0]),) if d.phase == "pull" else d.outbox
        return d._replace(cursor=cur(d.cursor), outbox=outbox)

    srv = s.server
    return s._replace(
        devices=tuple(map(dev, s.devices)),
        server=srv._replace(
            recs=tuple(map(rec, srv.recs)), last=rank[srv.last], purged=rank[srv.purged], restored=rank[srv.restored]
        ),
        backup=s.backup and (tuple(map(rec, s.backup[0])), rank[s.backup[1]], rank[s.backup[2]]),
    )


def trace(parents, key, last_step):
    steps = [last_step]
    while parents[key] is not None:
        key, step = parents[key]
        steps.append(step)
    return steps[::-1]


def check(opts):
    model = Model(opts)
    start = canonical(model.initial())
    parents = {start: None}
    queue = deque([start])
    found = {}
    began = time.monotonic()
    while queue:
        state = queue.popleft()
        for step, nxt, violation in model.successors(state):
            key = canonical(nxt)
            if violation is None and model.diverged(key):
                violation = "converged"
            if violation:
                # Breadth first, so the first is a shortest. Don't explore past a broken state.
                if violation not in found:
                    found[violation] = trace(parents, state, step)
                    print(f"\nBROKEN {violation}, in {len(found[violation])} steps:", flush=True)
                    for n, line in enumerate(found[violation], 1):
                        print(f"  {n:2}. {line}")
                continue
            if key not in parents:
                parents[key] = (state, step)
                queue.append(key)
                if len(parents) % 500_000 == 0:
                    print(f"... {len(parents):,} states, {time.monotonic() - began:.0f} s", file=sys.stderr, flush=True)
                if len(parents) >= opts.max_states:
                    print(f"\nstopped at {len(parents):,} states: NOT exhaustive")
                    return found, False
    print(f"\n{len(parents):,} states explored in {time.monotonic() - began:.0f} s")
    return found, True


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--devices", type=int, default=2, choices=(2, 3))
    p.add_argument("--edits", type=int, default=3, help="creates, edits and deletes in all")
    p.add_argument("--interrupts", type=int, default=1, help="stopped syncs and lost responses in all")
    p.add_argument("--purges", type=int, default=1)
    p.add_argument("--restores", type=int, default=1, help="backups, and restores from them")
    p.add_argument("--max-states", type=int, default=8_000_000)
    # Turning a safeguard off shows the check can see what it guards against.
    for name in ("discard", "read-before", "restart-unfinished", "restore-detection", "purge-detection"):
        p.add_argument(f"--without-{name}", action="store_true")
    opts = p.parse_args()
    found, exhaustive = check(opts)
    if not found and exhaustive:
        print("converged and no-loss hold")
    sys.exit(1 if found or not exhaustive else 0)


if __name__ == "__main__":
    main()
