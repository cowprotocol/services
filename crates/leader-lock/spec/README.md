# Quint model of the leader lock

`leader_lock.qnt` is a model of this crate and of the Postgres side of the
lock. Use it to check that at most one instance leads at a time, and that a
leader-only action ends before another instance leads.

The folder `report/` has the traces of the bugs that the model found, as
space-time diagrams: [`report/README.md`](report/README.md) shows them as
images, and `report/traces.html` is the interactive page.

## What the model contains

- The heartbeat task and `Session` of `LeaderPgLock`: connect, try the lock,
  ping, query timeout, the lease and its term, the connection of a failed
  query that stays open until the next beat, and release.
- Postgres: sessions, the advisory lock, `idle_session_timeout`, the close of
  a session when the client drops it, and (optional) a session that Postgres
  ends on its own.
- The network: delayed and lost messages. TCP delivers data before the close.
- `LeaderLockTracker`: `last_term` and the `is_leader` gauge.
- One cycle of the autopilot run loop: `update`, the delta state, the
  `is_leader` check, and the leader-only action after it.

Time is in ticks. Postgres closes a silent session exactly at its deadline.
All other timers can run late, as a frozen task does.

## Run it

Install Quint (needs Node.js), or use `npx @informalsystems/quint` in place of
`quint`:

```sh
npm install -g @informalsystems/quint
cd crates/leader-lock/spec
quint typecheck leader_lock.qnt
quint test leader_lock.qnt --main=leader_lock_tests
```

Random simulation. A run finds no violation of `Safety`:

```sh
quint run leader_lock.qnt --main=leader_lock_small --invariant=Safety \
  --max-steps=300 --max-samples=20000
quint run leader_lock.qnt --main=leader_lock_prod --invariant=Safety \
  --max-steps=1500 --max-samples=5000
```

A run finds a violation of each of these:

```sh
# Postgres ends a session on its own: two leaders until the next ping
quint run leader_lock.qnt --main=leader_lock_server_kills --invariant=MutualExclusion --max-steps=300
# a lease longer than the idle timeout: two leaders
quint run leader_lock.qnt --main=leader_lock_long_lease --invariant=MutualExclusion --max-steps=300
# witness: the model gets to a handover
quint run leader_lock.qnt --main=leader_lock_small --invariant=NoHandover --max-steps=300
```

The random simulation is weak for `NoEffectWhileOtherLeads` and
`NoStaleDelta`. Before the fix, it did not find their violations in 100,000
traces: each needs a chain of about five specific steps in a short time. The
scripted tests `failedPingKeepsTheLockForOneHeartbeatTest` and
`lockLostAndRetakenEndsTheTermTest` follow those chains.

`leader_lock_pre_fix_tests` sets `PRE_FIX = true`: the lock before its
fixes. Each of its runs ends in a state that violates `Safety`.

## Show a trace

`trace_view.py` shows an ITF trace as a timeline, or as a Mermaid sequence
diagram with `--mermaid`:

```sh
quint test leader_lock.qnt --main=leader_lock_pre_fix_tests \
  --out-itf='pre_{test}_{seq}.itf.json'
quint run leader_lock.qnt --main=leader_lock_server_kills \
  --invariant=MutualExclusion --max-steps=60 --mbt --seed=3 --out-itf=kill.itf.json
python3 trace_view.py kill.itf.json
python3 trace_view.py --mermaid kill.itf.json
```

A random run gives a long trace. Try some seeds and keep the shortest one.

`--html out.html manifest.json` writes a page with a space-time diagram for
each trace: one vertical line for each instance and one for Postgres, one row
for each step, and messages as arrows from the step that sent them to the step
that received them. Click a row to see the full state after that step, with
the changed values and the properties. The manifest gives the sections and
their traces:

```json
{"title": "…", "intro": "…", "sections": [{"title": "…", "status": "fixed",
  "summary": ["…"], "charts": [{"caption": "…", "trace": "kill.itf.json", "bad": true}]}]}
```

`status` is `ok`, `fixed`, `open` or `config`. The page template is
`trace_report.html`.

Bounded model checking with Apalache (needs Java 17 or later) searches all
paths up to the step limit. Nobody has run it on this model yet:

```sh
quint verify leader_lock.qnt --main=leader_lock_small --invariant=Safety --max-steps=15
```

## Properties

`Safety` contains these:

- `MutualExclusion`: at most one instance has `is_leader() == true`.
- `LeaderHoldsServerLock`: the session of a leader is open and holds the lock.
- `LeaseStartsBeforeServerActivity`: a lease starts no later than the last
  query that Postgres ran on the session. This is the reason for
  `MutualExclusion`: Postgres frees the lock no earlier than
  `lease end + IDLE_TIMEOUT - LEADER_FOR`.
- `HoldsLockOnlyWithSession`: `holds_lock` is true only with a session.
- `GaugeMatchesTracker`: the gauge shows the result of the last `update`.
- `NoEffectWhileOtherLeads`: an action that occurs less than `HEARTBEAT` after
  its `is_leader()` check occurs before another instance leads. A failed
  connection stays open until the next beat for this reason.
- `NoStaleDelta`: no instance sends a delta on an auction that another
  instance replaced. A lock lost and taken back between two `update()` calls
  starts a new term, and `update()` returns false once.
- `StoppedGaugeIsZero`: after `release()` the gauge shows 0.

The known gap: if Postgres ends a session on its own (a restart, a failover,
`pg_terminate_backend`), two instances lead until the next ping of the old
leader fails. This is at most `LEADER_FOR` after its last ping.

## Parameters

`leader_lock_prod` uses the timings of the code in ticks of 200 ms:
`IDLE_TIMEOUT = 50`, `HEARTBEAT = 10`, `FOLLOWER_POLL = 1`,
`QUERY_TIMEOUT = 25`, `LEADER_FOR = 40`. `leader_lock_small` keeps the same
shares with `IDLE_TIMEOUT = 10`. If you change a timing in
`leader_pg_lock.rs`, change the instances too.

`CYCLE` is the time between two `update()` calls of the run loop: one block
(12 s on mainnet). A cycle can also start late. `MAX_ACT_DELAY` is the time
budget of a leader-only action after its check. The instances set it to
`HEARTBEAT`, the margin of the code.
