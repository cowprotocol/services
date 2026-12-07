# Leader lock: traces of the Quint model

Each section shows a path of crates/leader-lock/spec/leader_lock.qnt. The charts marked ✗ end in a state that breaks a property. The charts marked ✓ follow the same path with the fixed lock.

Open `traces.html` in a browser for the interactive page: click a step to see
the full state after it, the values that it changed, and the properties.
The PNGs below are the same diagrams without the state panel.

How to read a diagram: there is one vertical line for each instance and one
for Postgres, and time goes down. Each row is one step of the model. A
diagonal arrow is a message, from the step that sent it to the step that
received it. A colored bar on an instance is its lease (`is_leader()` is
true). The bar on Postgres shows the session that holds the lock, in the color
of its owner. A red row is a step that breaks a property.

To make the traces, the page and the PNGs again, run `./make.sh`.

## 1. A correct handover (✓ correct)

This is the reference. The leader a stops its pings. Its lease ends at t = 8. Postgres ends its silent session at t = 10 (idle_session_timeout), which frees the lock. b takes the lock at t = 11.

The 2 ticks between the end of the lease of a and the first lease of b are the margin for an action that a started before its lease ended.

### ✓ The silent leader loses the lock (silentLeaderLosesTheLockTest)

![The silent leader loses the lock (silentLeaderLosesTheLockTest)](png/fixed_silentLeaderLosesTheLockTest.png)

Trace: [`fixed_silentLeaderLosesTheLockTest.itf.json`](traces/fixed_silentLeaderLosesTheLockTest.itf.json)

## 2. An action after a failed ping (✓ fixed)

The ping of a is lost. At t = 7, a checks is_leader() (true) and starts a leader-only action. Then the ping times out.

Before the fix, a closed the connection at once. Postgres freed the lock, and b took it, before the action of a occurred. After the fix, a keeps the failed connection open until its next beat, 2 ticks later. Thus b cannot lead until then, and the action of a occurs first.

### ✗ Before the fix (failedPingClosesTheConnectionTest)

At t = 7, the order of the steps is: check, timeout, close, b takes the lock, the action of a.

![Before the fix (failedPingClosesTheConnectionTest)](png/pre_failedPingClosesTheConnectionTest.png)

Trace: [`pre_failedPingClosesTheConnectionTest.itf.json`](traces/pre_failedPingClosesTheConnectionTest.itf.json)

### ✓ After the fix (failedPingKeepsTheLockForOneHeartbeatTest)

![After the fix (failedPingKeepsTheLockForOneHeartbeatTest)](png/fixed_failedPingKeepsTheLockForOneHeartbeatTest.png)

Trace: [`fixed_failedPingKeepsTheLockForOneHeartbeatTest.itf.json`](traces/fixed_failedPingKeepsTheLockForOneHeartbeatTest.itf.json)

## 3. A delta on a replaced auction (✓ fixed)

a sends an auction, then loses the lock. b takes the lock and sends its own auction. Then b loses the lock and a takes it back, all between two update() calls of a.

Before the fix, update() saw a leader before and a leader now, so a sent a delta on its old auction. The drivers had the auction of b, so the delta was wrong. After the fix, the lease has a term. The term changed (1 to 2), so update() returns false once and a resets its delta state. The next update() sends a full auction.

### ✗ Before the fix (lockLostAndRetakenSendsAStaleDeltaTest)

![Before the fix (lockLostAndRetakenSendsAStaleDeltaTest)](png/pre_lockLostAndRetakenSendsAStaleDeltaTest.png)

Trace: [`pre_lockLostAndRetakenSendsAStaleDeltaTest.itf.json`](traces/pre_lockLostAndRetakenSendsAStaleDeltaTest.itf.json)

### ✓ After the fix (lockLostAndRetakenEndsTheTermTest)

![After the fix (lockLostAndRetakenEndsTheTermTest)](png/fixed_lockLostAndRetakenEndsTheTermTest.png)

Trace: [`fixed_lockLostAndRetakenEndsTheTermTest.itf.json`](traces/fixed_lockLostAndRetakenEndsTheTermTest.itf.json)

## 4. The gauge after release (✓ fixed)

The lease of a ends after its last update(), and then the run loop stops. Before the fix, release() set the gauge to 0 only if is_leader() was true, so the gauge stayed at 1. After the fix, release() also looks at the term of the last update().

### ✗ Before the fix (releaseAfterLapseKeepsTheGaugeTest)

![Before the fix (releaseAfterLapseKeepsTheGaugeTest)](png/pre_releaseAfterLapseKeepsTheGaugeTest.png)

Trace: [`pre_releaseAfterLapseKeepsTheGaugeTest.itf.json`](traces/pre_releaseAfterLapseKeepsTheGaugeTest.itf.json)

### ✓ After the fix (releaseAfterLapseClearsTheGaugeTest)

![After the fix (releaseAfterLapseClearsTheGaugeTest)](png/fixed_releaseAfterLapseClearsTheGaugeTest.png)

Trace: [`fixed_releaseAfterLapseClearsTheGaugeTest.itf.json`](traces/fixed_releaseAfterLapseClearsTheGaugeTest.itf.json)

## 5. Postgres ends the session of the leader (✗ open)

A restart, a failover or pg_terminate_backend ends the session of a. Postgres frees the lock at once, but a does not know it until its next ping fails. In that time, a and b both lead.

In the code this is about 2 s, and at most 8 s (LEADER_FOR). A full fix makes a new leader wait LEADER_FOR after it takes the lock, which makes each handover 8 s slower.

### ✗ Scripted (killedSessionGivesTwoLeadersTest)

The test continues after the overlap: the next ping of a fails, and a stops leading.

![Scripted (killedSessionGivesTwoLeadersTest)](png/fixed_killedSessionGivesTwoLeadersTest.png)

Trace: [`fixed_killedSessionGivesTwoLeadersTest.itf.json`](traces/fixed_killedSessionGivesTwoLeadersTest.itf.json)

### ✗ Found by a random run (leader_lock_server_kills, seed 3)

![Found by a random run (leader_lock_server_kills, seed 3)](png/random_server_kill.png)

Trace: [`random_server_kill.itf.json`](traces/random_server_kill.itf.json)

## 6. A lease longer than the idle timeout (! config check)

This is a check of the timings, not a bug of the code. With LEADER_FOR = 11 and IDLE_TIMEOUT = 10, Postgres can end the session of a while its lease is still valid. The code uses LEADER_FOR = IDLE_TIMEOUT - HEARTBEAT (8 s of 10 s).

### ✗ Found by a random run (leader_lock_long_lease, seed 6)

The ping of a at t = 9 does not get to Postgres in time. Postgres ends the session at t = 14, but the lease of a is valid until t = 15.

![Found by a random run (leader_lock_long_lease, seed 6)](png/random_long_lease.png)

Trace: [`random_long_lease.itf.json`](traces/random_long_lease.itf.json)
