// Exhaustive formal model of the universal-browser-sync sync loop.
//
// Models `extension/src/sync/engine.ts` (`SyncEngine.pull`/`push`, cursor/epoch handling) against
// the server's record storage, with pages and upload batches of one record, and a collection that
// merges as `extension/src/collections/bookmarks.ts` does (`staged`, `mirror`, `reconcile`,
// `forgetRemote`). Devices edit, sync, are stopped partway and lose upload responses; the server
// purges tombstones and is restored from a backup.
//
// Checked in every reachable state (exhaustive TLC exploration):
//   inv_converged  A device that is idle, has read to the server's latest write and has nothing to
//                  upload holds exactly what the server holds.
//   inv_no_loss    No device removes a record that nobody deleted.
//
// Checked as temporal liveness (with fairness):
//   eventually_idle  No device gets permanently stuck in a sync loop (pull/collect/upload).
//
// Assumes: timestamps never repeat or go back, even across a restore; a merge is atomic (stopping
// inside one is left to `extension/tests/bookmarks.property.test.ts`); no purge happens while a
// sync is running, since a tombstone is 90 days old before it goes.
//
// Verify (complete state-space exploration via TLC):
//   quint verify --backend=tlc --main=sync_model docs/models/sync_model.qnt
//
// Safeguard mutation checks (each removes one safeguard and MUST fail TLC):
//   quint verify --backend=tlc --main=sync_model_without_discard docs/models/sync_model.qnt
//   quint verify --backend=tlc --main=sync_model_without_read_before docs/models/sync_model.qnt
//   quint verify --backend=tlc --main=sync_model_without_restart_unfinished docs/models/sync_model.qnt
//   quint verify --backend=tlc --main=sync_model_without_restore_detection docs/models/sync_model.qnt
//   quint verify --backend=tlc --main=sync_model_without_purge_detection docs/models/sync_model.qnt

module sync_model_core {
  const WITHOUT_DISCARD: bool
  const WITHOUT_READ_BEFORE: bool
  const WITHOUT_RESTART_UNFINISHED: bool
  const WITHOUT_RESTORE_DETECTION: bool
  const WITHOUT_PURGE_DETECTION: bool
  const MAX_EDITS: int
  const MAX_INTERRUPTS: int
  const MAX_PURGES: int
  const MAX_RESTORES: int

  pure val IDS: Set[int] = Set(0, 1)
  pure val DEVICES: Set[int] = Set(0, 1)
  pure val GONE: int = 0
  pure val NONE: int = -1
  pure val VAL1: int = 1
  pure val VAL2: int = 2

  type Cursor = {
    present: bool,
    since: int,
    last: int,
    complete: bool,
    full: bool,
    epoch: int,
    read_before: int,
  }

  type ServerRec = {
    present: bool,
    ts: int,
    v: int,
  }

  type Device = {
    local: int -> int,
    mirror: int -> int,
    staged: int -> int,
    cursor: Cursor,
    pull_cursor: Cursor,
    phase: str,
    live: Set[int],
    deleted: Set[int],
    outbox: int -> int,
  }

  type Server = {
    recs: int -> ServerRec,
    last: int,
    purged: int,
    restored: int,
    epoch: int,
  }

  type Backup = {
    present: bool,
    recs: int -> ServerRec,
    last: int,
    purged: int,
  }

  type Budget = {
    edits: int,
    interrupts: int,
    purges: int,
    backups: int,
    restores: int,
  }

  pure val NO_CURSOR: Cursor = {
    present: false,
    since: 0,
    last: 0,
    complete: false,
    full: false,
    epoch: 0,
    read_before: 0,
  }

  pure val NO_REC: ServerRec = { present: false, ts: 0, v: GONE }
  pure val EMPTY_LOCAL: int -> int = IDS.mapBy(_ => GONE)
  pure val EMPTY_STAGED: int -> int = IDS.mapBy(_ => NONE)
  pure val EMPTY_OUTBOX: int -> int = IDS.mapBy(_ => NONE)
  pure val EMPTY_RECS: int -> ServerRec = IDS.mapBy(_ => NO_REC)

  pure def max_int(a: int, b: int): int = if (a >= b) a else b

  pure def from_start(ep: int, rb: int): Cursor = {
    present: true,
    since: 0,
    last: 0,
    complete: false,
    full: true,
    epoch: ep,
    read_before: rb,
  }

  pure def read_up_to(c: Cursor): int = if (c.complete) c.last else c.since

  pure def most_read(c: Cursor): int = max_int(read_up_to(c), c.read_before)

  pure def to_idle(d: Device): Device = {
    ...d,
    phase: "idle",
    live: Set(),
    deleted: Set(),
    pull_cursor: NO_CURSOR,
    outbox: EMPTY_OUTBOX,
  }

  // ---- timestamp canonicalization ----
  // Only the relative order of timestamps matters: renumbering them densely merges equivalent states.

  pure def all_timestamps(devs: int -> Device, srv: Server, bkp: Backup): Set[int] = {
    val srv_ts = Set(0, srv.last, srv.purged, srv.restored)
      .union(IDS.filter(i => srv.recs.get(i).present).map(i => srv.recs.get(i).ts))
    val bkp_ts = if (bkp.present) {
      Set(bkp.last, bkp.purged)
        .union(IDS.filter(i => bkp.recs.get(i).present).map(i => bkp.recs.get(i).ts))
    } else Set()
    val dev_ts = DEVICES.fold(Set(), (acc, n) => {
      val d = devs.get(n)
      val c_ts = if (d.cursor.present) Set(d.cursor.since, d.cursor.last, d.cursor.read_before) else Set()
      val p_ts = if (d.phase == "pull" and d.pull_cursor.present) {
        Set(d.pull_cursor.since, d.pull_cursor.last, d.pull_cursor.read_before)
      } else Set()
      acc.union(c_ts).union(p_ts)
    })
    srv_ts.union(bkp_ts).union(dev_ts)
  }

  pure def latest_ts(devs: int -> Device, srv: Server, bkp: Backup): int =
    all_timestamps(devs, srv, bkp).fold(0, (m, t) => max_int(m, t))

  pure def rank(ts_set: Set[int], t: int): int = ts_set.filter(x => x < t).size()

  pure def norm_cursor(ts_set: Set[int], c: Cursor): Cursor =
    if (not(c.present)) NO_CURSOR
    else {
      ...c,
      since: rank(ts_set, c.since),
      last: rank(ts_set, c.last),
      read_before: rank(ts_set, c.read_before),
    }

  pure def norm_recs(ts_set: Set[int], recs: int -> ServerRec): int -> ServerRec =
    IDS.mapBy(i => {
      val r = recs.get(i)
      if (r.present) { ...r, ts: rank(ts_set, r.ts) } else NO_REC
    })

  pure def norm_device(ts_set: Set[int], d: Device): Device = {
    ...d,
    cursor: norm_cursor(ts_set, d.cursor),
    pull_cursor: if (d.phase == "pull") norm_cursor(ts_set, d.pull_cursor) else NO_CURSOR,
  }

  pure def norm_server(ts_set: Set[int], srv: Server): Server = {
    ...srv,
    recs: norm_recs(ts_set, srv.recs),
    last: rank(ts_set, srv.last),
    purged: rank(ts_set, srv.purged),
    restored: rank(ts_set, srv.restored),
  }

  pure def norm_backup(ts_set: Set[int], bkp: Backup): Backup =
    if (not(bkp.present)) bkp
    else {
      ...bkp,
      recs: norm_recs(ts_set, bkp.recs),
      last: rank(ts_set, bkp.last),
      purged: rank(ts_set, bkp.purged),
    }

  // ---- engine transitions ----

  pure def begin_pull(d: Device): Device = {
    val c0 = if (d.cursor.present) d.cursor else from_start(0, 0)
    val fresh = c0.full or c0.since == 0
    val staged1 = if (fresh and not(WITHOUT_DISCARD)) EMPTY_STAGED else d.staged
    val rb = if (WITHOUT_READ_BEFORE) 0 else most_read(c0)
    val c1 = if (fresh) from_start(c0.epoch, rb) else c0
    {
      ...d,
      phase: "pull",
      staged: staged1,
      live: Set(),
      deleted: Set(),
      pull_cursor: c1,
      outbox: EMPTY_OUTBOX,
    }
  }

  pure def do_restart(d: Device, c: Cursor, forget: bool): Device = {
    val mirror1 = if (forget) EMPTY_LOCAL else d.mirror
    val staged1 = if (c.since == 0 and not(WITHOUT_DISCARD)) EMPTY_STAGED else d.staged
    {
      ...d,
      cursor: c,
      mirror: mirror1,
      staged: staged1,
      live: Set(),
      deleted: Set(),
      pull_cursor: c,
    }
  }

  pure def min_rec_id(recs: int -> ServerRec, eligible: Set[int]): int =
    eligible.fold(-1, (best, i) =>
      if (best == -1) i
      else if (recs.get(i).ts < recs.get(best).ts or (recs.get(i).ts == recs.get(best).ts and i < best)) i
      else best
    )

  pure def pull_page(srv: Server, d: Device): Device = {
    val c = d.pull_cursor
    val rb = if (WITHOUT_READ_BEFORE) 0 else most_read(c)
    val lost_epoch = c.epoch != 0 and c.epoch != srv.epoch
    if (lost_epoch) {
      val lost = most_read(c) > srv.restored and not(WITHOUT_RESTORE_DETECTION)
      val nxt =
        if (lost) from_start(srv.epoch, 0)
        else if (not(c.complete) and c.since > 0 and not(WITHOUT_RESTART_UNFINISHED)) from_start(srv.epoch, rb)
        else { ...c, epoch: srv.epoch }
      do_restart(d, nxt, lost)
    } else if (not(c.full) and c.epoch != 0 and srv.last < read_up_to(c)) {
      do_restart(d, from_start(srv.epoch, 0), true)
    } else if (not(c.full) and srv.purged > read_up_to(c) and not(WITHOUT_PURGE_DETECTION)) {
      do_restart(d, from_start(srv.epoch, rb), false)
    } else {
      val eligible = IDS.filter(i => srv.recs.get(i).present and srv.recs.get(i).ts > c.since)
      val more = eligible.size() > 1
      val has_page = eligible.size() > 0
      val picked = if (has_page) min_rec_id(srv.recs, eligible) else -1
      val picked_rec = if (has_page) srv.recs.get(picked) else NO_REC
      val live1 = if (has_page and picked_rec.v != GONE) d.live.union(Set(picked)) else d.live
      val deleted1 = if (has_page and picked_rec.v == GONE) d.deleted.union(Set(picked)) else d.deleted
      val staged1 = if (has_page) d.staged.set(picked, picked_rec.v) else d.staged

      val do_reconcile = not(more) and c.full
      val missing = IDS.filter(i => d.mirror.get(i) != GONE and not(live1.contains(i)) and not(deleted1.contains(i)))
      val mirrored = IDS.filter(i => d.mirror.get(i) != GONE)
      val mass_delete_guard = do_reconcile and missing.size() > 0 and missing.size() == mirrored.size()

      val mirror2 =
        if (mass_delete_guard) IDS.mapBy(i => if (missing.contains(i)) GONE else d.mirror.get(i))
        else d.mirror
      val staged2 =
        if (do_reconcile and not(mass_delete_guard)) IDS.mapBy(i => if (missing.contains(i)) GONE else staged1.get(i))
        else staged1

      val page_ts = if (has_page) picked_rec.ts else c.since
      val nxt: Cursor =
        if (more) {
          present: true,
          since: page_ts,
          last: srv.last,
          complete: false,
          full: c.full,
          epoch: srv.epoch,
          read_before: c.read_before,
        } else {
          present: true,
          since: page_ts,
          last: srv.last,
          complete: true,
          full: false,
          epoch: srv.epoch,
          read_before: 0,
        }
      {
        ...d,
        staged: staged2,
        mirror: mirror2,
        cursor: nxt,
        live: live1,
        deleted: deleted1,
        phase: if (more) "pull" else "collect",
        pull_cursor: if (more) nxt else NO_CURSOR,
        outbox: EMPTY_OUTBOX,
      }
    }
  }

  pure def do_collect(d: Device, udel: Set[int]): { dev: Device, lost: bool } = {
    val local1 = IDS.mapBy(i => {
      val inc = d.staged.get(i)
      val here = d.local.get(i)
      val was = d.mirror.get(i)
      if (inc == NONE) here
      else if (inc == GONE) (if (here == was) GONE else here)
      else if (here == was or (here == GONE and inc != was)) inc
      else here
    })
    val mirror1 = IDS.mapBy(i => {
      val inc = d.staged.get(i)
      if (inc == NONE) d.mirror.get(i) else inc
    })
    val lost = IDS.exists(i => {
      val inc = d.staged.get(i)
      val here = d.local.get(i)
      val was = d.mirror.get(i)
      inc == GONE and here == was and here != GONE and not(udel.contains(i))
    })
    val outbox1 = IDS.mapBy(i => if (local1.get(i) != mirror1.get(i)) local1.get(i) else NONE)
    val has_out = IDS.exists(i => outbox1.get(i) != NONE)
    val d1 = { ...d, local: local1, mirror: mirror1, staged: EMPTY_STAGED }
    val d2 =
      if (has_out) {
        ...d1,
        phase: "upload",
        outbox: outbox1,
        live: Set(),
        deleted: Set(),
        pull_cursor: NO_CURSOR,
      } else to_idle(d1)
    { dev: d2, lost: lost }
  }

  // ---- state variables ----

  var devices: int -> Device
  var server: Server
  var backup: Backup
  var created: Set[int]
  var user_deleted: Set[int]
  var budget: Budget
  var lost_record: bool

  action commit_normalized(
    devs1: int -> Device,
    srv1: Server,
    bkp1: Backup,
    created1: Set[int],
    udel1: Set[int],
    budget1: Budget,
    lost1: bool
  ): bool = {
    val ts_set = all_timestamps(devs1, srv1, bkp1)
    all {
      devices' = DEVICES.mapBy(n => norm_device(ts_set, devs1.get(n))),
      server' = norm_server(ts_set, srv1),
      backup' = norm_backup(ts_set, bkp1),
      created' = created1,
      user_deleted' = udel1,
      budget' = budget1,
      lost_record' = lost1,
    }
  }

  action init = {
    val init_dev: Device = {
      local: EMPTY_LOCAL,
      mirror: EMPTY_LOCAL,
      staged: EMPTY_STAGED,
      cursor: NO_CURSOR,
      pull_cursor: NO_CURSOR,
      phase: "idle",
      live: Set(),
      deleted: Set(),
      outbox: EMPTY_OUTBOX,
    }
    all {
      devices' = DEVICES.mapBy(_ => init_dev),
      server' = { recs: EMPTY_RECS, last: 0, purged: 0, restored: 0, epoch: 1 },
      backup' = { present: false, recs: EMPTY_RECS, last: 0, purged: 0 },
      created' = Set(),
      user_deleted' = Set(),
      budget' = {
        edits: MAX_EDITS,
        interrupts: MAX_INTERRUPTS,
        purges: MAX_PURGES,
        backups: MAX_RESTORES,
        restores: MAX_RESTORES,
      },
      lost_record' = false,
    }
  }

  // ---- actions ----

  action create_record(n: int, i: int): bool = all {
    budget.edits > 0,
    not(created.contains(i)),
    // Records are interchangeable: create them in order to cut symmetry.
    IDS.filter(j => j < i).forall(j => created.contains(j)),
    // Devices are interchangeable while identical before any record exists.
    (created == Set() and devices.get(0) == devices.get(1)) implies (n == 0),
    val d = devices.get(n)
    val d1 = { ...d, local: d.local.set(i, VAL1) }
    commit_normalized(
      devices.set(n, d1),
      server,
      backup,
      created.union(Set(i)),
      user_deleted,
      { ...budget, edits: budget.edits - 1 },
      lost_record
    ),
  }

  action edit_record(n: int, i: int): bool = all {
    budget.edits > 0,
    created.contains(i),
    devices.get(n).local.get(i) != GONE,
    val d = devices.get(n)
    val other = if (d.local.get(i) == VAL1) VAL2 else VAL1
    val d1 = { ...d, local: d.local.set(i, other) }
    commit_normalized(
      devices.set(n, d1),
      server,
      backup,
      created,
      user_deleted,
      { ...budget, edits: budget.edits - 1 },
      lost_record
    ),
  }

  action delete_record(n: int, i: int): bool = all {
    budget.edits > 0,
    created.contains(i),
    devices.get(n).local.get(i) != GONE,
    val d = devices.get(n)
    val d1 = { ...d, local: d.local.set(i, GONE) }
    commit_normalized(
      devices.set(n, d1),
      server,
      backup,
      created,
      user_deleted.union(Set(i)),
      { ...budget, edits: budget.edits - 1 },
      lost_record
    ),
  }

  action start_sync(n: int): bool = all {
    devices.get(n).phase == "idle",
    val d1 = begin_pull(devices.get(n))
    commit_normalized(devices.set(n, d1), server, backup, created, user_deleted, budget, lost_record),
  }

  action start_sync_upload_first(n: int): bool = all {
    devices.get(n).phase == "idle",
    devices.get(n).cursor.present,
    devices.get(n).cursor.complete,
    val res = do_collect(devices.get(n), user_deleted)
    commit_normalized(
      devices.set(n, res.dev),
      server,
      backup,
      created,
      user_deleted,
      budget,
      lost_record or res.lost
    ),
  }

  action stop_device(n: int): bool = all {
    devices.get(n).phase != "idle",
    budget.interrupts > 0,
    val d1 = to_idle(devices.get(n))
    commit_normalized(
      devices.set(n, d1),
      server,
      backup,
      created,
      user_deleted,
      { ...budget, interrupts: budget.interrupts - 1 },
      lost_record
    ),
  }

  action step_pull(n: int): bool = all {
    devices.get(n).phase == "pull",
    val d1 = pull_page(server, devices.get(n))
    commit_normalized(devices.set(n, d1), server, backup, created, user_deleted, budget, lost_record),
  }

  action step_collect(n: int): bool = all {
    devices.get(n).phase == "collect",
    val res = do_collect(devices.get(n), user_deleted)
    commit_normalized(
      devices.set(n, res.dev),
      server,
      backup,
      created,
      user_deleted,
      budget,
      lost_record or res.lost
    ),
  }

  action upload_412(n: int): bool = all {
    devices.get(n).phase == "upload",
    devices.get(n).cursor.last != server.last,
    val d1 = begin_pull(devices.get(n))
    commit_normalized(devices.set(n, d1), server, backup, created, user_deleted, budget, lost_record),
  }

  action upload_record(n: int, i: int): bool = all {
    devices.get(n).phase == "upload",
    devices.get(n).cursor.last == server.last,
    devices.get(n).outbox.get(i) != NONE,
    val d = devices.get(n)
    val v = d.outbox.get(i)
    val ts = latest_ts(devices, server, backup) + 1
    val srv1 = { ...server, recs: server.recs.set(i, { present: true, ts: ts, v: v }), last: ts }
    val out1 = d.outbox.set(i, NONE)
    val has_more = IDS.exists(j => out1.get(j) != NONE)
    val c1: Cursor = { present: true, since: ts, last: ts, complete: true, full: false, epoch: d.cursor.epoch, read_before: 0 }
    val d_base = { ...d, mirror: d.mirror.set(i, v), cursor: c1, outbox: out1 }
    val d1 = if (has_more) d_base else to_idle(d_base)
    commit_normalized(devices.set(n, d1), srv1, backup, created, user_deleted, budget, lost_record),
  }

  action upload_record_lost_response(n: int, i: int): bool = all {
    devices.get(n).phase == "upload",
    devices.get(n).cursor.last == server.last,
    devices.get(n).outbox.get(i) != NONE,
    budget.interrupts > 0,
    val d = devices.get(n)
    val v = d.outbox.get(i)
    val ts = latest_ts(devices, server, backup) + 1
    val srv1 = { ...server, recs: server.recs.set(i, { present: true, ts: ts, v: v }), last: ts }
    val d1 = to_idle(d)
    commit_normalized(
      devices.set(n, d1),
      srv1,
      backup,
      created,
      user_deleted,
      { ...budget, interrupts: budget.interrupts - 1 },
      lost_record
    ),
  }

  action server_purge(i: int): bool = all {
    budget.purges > 0,
    DEVICES.forall(n => devices.get(n).phase == "idle"),
    server.recs.get(i).present,
    server.recs.get(i).v == GONE,
    val cutoff = server.recs.get(i).ts
    val recs1 = IDS.mapBy(j => {
      val r = server.recs.get(j)
      if (r.present and r.v == GONE and r.ts <= cutoff) NO_REC else r
    })
    val srv1 = { ...server, recs: recs1, purged: max_int(server.purged, cutoff) }
    commit_normalized(
      devices,
      srv1,
      backup,
      created,
      user_deleted,
      { ...budget, purges: budget.purges - 1 },
      lost_record
    ),
  }

  action server_backup: bool = all {
    budget.backups > 0,
    val bkp1: Backup = { present: true, recs: server.recs, last: server.last, purged: server.purged }
    commit_normalized(
      devices,
      server,
      bkp1,
      created,
      user_deleted,
      { ...budget, backups: budget.backups - 1 },
      lost_record
    ),
  }

  action server_restore: bool = all {
    budget.restores > 0,
    backup.present,
    val srv1: Server = {
      recs: backup.recs,
      last: backup.last,
      purged: backup.purged,
      restored: backup.last,
      epoch: server.epoch + 1,
    }
    commit_normalized(
      devices,
      srv1,
      backup,
      created,
      user_deleted,
      { ...budget, restores: budget.restores - 1 },
      lost_record
    ),
  }

  action step = any {
    nondet n = DEVICES.oneOf()
    any {
      nondet i = IDS.oneOf()
      any {
        create_record(n, i),
        edit_record(n, i),
        delete_record(n, i),
        upload_record(n, i),
        upload_record_lost_response(n, i),
      },
      start_sync(n),
      start_sync_upload_first(n),
      stop_device(n),
      step_pull(n),
      step_collect(n),
      upload_412(n),
    },
    nondet i = IDS.oneOf()
    server_purge(i),
    server_backup,
    server_restore,
  }

  // ---- safety invariants ----

  pure def server_held(srv: Server): int -> int =
    IDS.mapBy(i => if (srv.recs.get(i).present) srv.recs.get(i).v else GONE)

  val inv_converged = DEVICES.forall(n => {
    val d = devices.get(n)
    val c = d.cursor
    val synced_and_idle =
      d.phase == "idle"
      and c.present
      and c.complete
      and c.epoch == server.epoch
      and c.last == server.last
      and IDS.forall(i => d.staged.get(i) == NONE)
      and d.local == d.mirror
    synced_and_idle implies d.local == server_held(server)
  })

  val inv_no_loss = not(lost_record)

  val inv_all = inv_converged and inv_no_loss

  // ---- temporal liveness ----

  action sync_progress(n: int): bool = any {
    step_pull(n),
    step_collect(n),
    upload_412(n),
    nondet i = IDS.oneOf()
    upload_record(n, i),
  }

  val all_vars = (devices, server, backup, created, user_deleted, budget, lost_record)

  // Under weak fairness of each device's sync steps, no device can get stuck in
  // pull/collect/upload (no deadlock, no infinite restart loop, no infinite 412 loop).
  temporal liveness_no_stuck_sync =
    (weakFair(sync_progress(0), all_vars) and weakFair(sync_progress(1), all_vars))
      implies DEVICES.forall(n => always((devices.get(n).phase != "idle") implies eventually(devices.get(n).phase == "idle")))
}

// Default verified model (all safeguards enabled, matches prior Python default bounds).
module sync_model {
  import sync_model_core(
    WITHOUT_DISCARD = false,
    WITHOUT_READ_BEFORE = false,
    WITHOUT_RESTART_UNFINISHED = false,
    WITHOUT_RESTORE_DETECTION = false,
    WITHOUT_PURGE_DETECTION = false,
    MAX_EDITS = 3,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}

// Temporal liveness model (complete state graph + fairness liveness check).
module sync_model_liveness {
  import sync_model_core(
    WITHOUT_DISCARD = false,
    WITHOUT_READ_BEFORE = false,
    WITHOUT_RESTART_UNFINISHED = false,
    WITHOUT_RESTORE_DETECTION = false,
    WITHOUT_PURGE_DETECTION = false,
    MAX_EDITS = 2,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}

// ---- Safeguard mutation modules (every one MUST fail TLC) ----

module sync_model_without_discard {
  import sync_model_core(
    WITHOUT_DISCARD = true,
    WITHOUT_READ_BEFORE = false,
    WITHOUT_RESTART_UNFINISHED = false,
    WITHOUT_RESTORE_DETECTION = false,
    WITHOUT_PURGE_DETECTION = false,
    MAX_EDITS = 3,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}

module sync_model_without_read_before {
  import sync_model_core(
    WITHOUT_DISCARD = false,
    WITHOUT_READ_BEFORE = true,
    WITHOUT_RESTART_UNFINISHED = false,
    WITHOUT_RESTORE_DETECTION = false,
    WITHOUT_PURGE_DETECTION = false,
    MAX_EDITS = 3,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}

module sync_model_without_restart_unfinished {
  import sync_model_core(
    WITHOUT_DISCARD = false,
    WITHOUT_READ_BEFORE = false,
    WITHOUT_RESTART_UNFINISHED = true,
    WITHOUT_RESTORE_DETECTION = false,
    WITHOUT_PURGE_DETECTION = false,
    MAX_EDITS = 3,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}

module sync_model_without_restore_detection {
  import sync_model_core(
    WITHOUT_DISCARD = false,
    WITHOUT_READ_BEFORE = false,
    WITHOUT_RESTART_UNFINISHED = false,
    WITHOUT_RESTORE_DETECTION = true,
    WITHOUT_PURGE_DETECTION = false,
    MAX_EDITS = 3,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}

module sync_model_without_purge_detection {
  import sync_model_core(
    WITHOUT_DISCARD = false,
    WITHOUT_READ_BEFORE = false,
    WITHOUT_RESTART_UNFINISHED = false,
    WITHOUT_RESTORE_DETECTION = false,
    WITHOUT_PURGE_DETECTION = true,
    MAX_EDITS = 3,
    MAX_INTERRUPTS = 1,
    MAX_PURGES = 1,
    MAX_RESTORES = 1
  ).*
}
