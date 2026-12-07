// -*- mode: Bluespec; -*-

/// A model of `crates/leader-lock`: the heartbeat of `LeaderPgLock`, the
/// Postgres session and advisory lock, `LeaderLockTracker`, and one cycle of
/// the autopilot run loop. Time is in ticks. See README.md for the runs.
module leader_lock {
  // ---------------------------------------------------------------------
  // Parameters
  // ---------------------------------------------------------------------

  /// The instances that compete for the lock.
  const INSTANCES: Set[str]
  /// Postgres closes a session that stays silent for this time.
  const IDLE_TIMEOUT: int
  /// `Session::heartbeat`: the time between two pings of the leader, and the
  /// wait after a failed query.
  const HEARTBEAT: int
  /// `Session::follower_poll`: the time between two lock attempts of a follower.
  const FOLLOWER_POLL: int
  /// `Session::query_timeout`: a query that takes longer fails.
  const QUERY_TIMEOUT: int
  /// `Session::leader_for`: the leader may act until this time after it sent
  /// its last successful query.
  const LEADER_FOR: int
  /// An action occurs less than this time after its true `is_leader()` check.
  const MAX_ACT_DELAY: int
  /// The time between two cycles of the run loop: one block.
  const CYCLE: int
  /// The longest step of `tick`.
  const MAX_JUMP: int
  /// When true, Postgres can end a session on its own: a restart, a failover,
  /// or `pg_terminate_backend`.
  const SERVER_KILLS: bool
  /// When true, the model is the lock before its fixes: a failed connection
  /// closes at once, `update` does not compare terms, and `release` sets the
  /// gauge to 0 only if `is_leader()` is true.
  const PRE_FIX: bool
  /// The simulator does a fault (lost message, crash, shutdown) in about one of
  /// FAULT_ODDS steps.
  const FAULT_ODDS: int

  // ---------------------------------------------------------------------
  // Types
  // ---------------------------------------------------------------------

  pure val NO_SESSION: int = -1
  pure val NO_LEASE: int = -1
  pure val NO_TERM: int = -1
  pure val NOBODY: str = ""

  /// A query of the heartbeat.
  type Op =
    | Ping     // `SELECT 1`
    | TryLock  // `pg_try_advisory_lock`, after a connect if there is no connection

  /// The answer of Postgres to a query.
  type Reply =
    | Locked(bool)
    | PingOk
    | Failed

  /// The data in flight on the connection of a session. The heartbeat sends a
  /// query only after it has the reply to the previous query.
  type Wire =
    | Quiet
    | ToServer(Op)
    | ToClient(Reply)

  type SessionState =
    | Unused
    | Connecting  // the client sent the connect and the first query
    | Open
    | Closed

  type Session = {
    owner: str,
    state: SessionState,
    // the time at which Postgres finished the last query of the session
    idleSince: int,
    // the client dropped the connection
    clientClosed: bool,
    wire: Wire
  }

  type Server = {
    sessions: int -> Session,
    lockOwner: int,
    nextSid: int
  }

  /// The heartbeat task of `LeaderPgLock::spawn_with_idle_timeout`.
  type Task =
    | Sleeping(int)                      // wakes up at this time
    | Awaiting({ sid: int, sent: int })  // in `Session::beat`
    | Stopped                            // released or crashed

  /// The place of the run loop in its cycle.
  type App =
    | Ready        // before `LeaderLockTracker::update`
    | Solving      // the auction is out, before the next `is_leader` check
    | Acting(int)  // the check was true at this time, the action did not occur yet

  type Client = {
    // `Session::conn`. The beat takes it out while a query is in flight.
    conn: int,
    // `Session::holds_lock`
    holdsLock: bool,
    task: Task,
    // `Session::failed`: the session of the last failed query, open until the next beat
    failedSid: int,
    // `Session::term`: how many times the client took the lock
    term: int,
    // `State::lease`: the lease of term `term` ends at this time
    leaderUntil: int,
    // `LeaderLockTracker::Enabled::last_term`
    lastTerm: int,
    // the `leader_lock_tracker_is_leader` gauge
    gauge: int,
    app: App,
    // the autopilot `DeltaState` has a previous auction
    hasDeltaBase: bool,
    // the run loop starts its next cycle at this time
    nextCycle: int
  }

  /// Variables for the properties only. The code does not have them.
  type Ghost = {
    // the instance that sent the last auction to the drivers
    lastSender: str,
    // an instance sent a delta on an auction that was not the last one
    staleDelta: bool,
    // a leader-only action occurred while another instance was the leader
    effectWhileOtherLeads: bool,
    // the instances that were the leader at some time
    everLed: Set[str]
  }

  // ---------------------------------------------------------------------
  // State
  // ---------------------------------------------------------------------

  var now: int
  var clients: str -> Client
  var server: Server
  var ghost: Ghost

  // ---------------------------------------------------------------------
  // Helpers
  // ---------------------------------------------------------------------

  pure val UNUSED_SESSION: Session = {
    owner: NOBODY,
    state: Unused,
    idleSince: 0,
    clientClosed: false,
    wire: Quiet
  }

  /// A new process: `LeaderPgLock::spawn` and `LeaderLockTracker::new`.
  pure def freshClient(t: int): Client = {
    conn: NO_SESSION,
    holdsLock: false,
    task: Sleeping(t),
    failedSid: NO_SESSION,
    term: 0,
    leaderUntil: NO_LEASE,
    lastTerm: NO_TERM,
    gauge: 0,
    app: Ready,
    hasDeltaBase: false,
    nextCycle: t
  }

  pure def stoppedClient(c: Client, gauge: int): Client = {
    ...c,
    conn: NO_SESSION,
    failedSid: NO_SESSION,
    holdsLock: false,
    task: Stopped,
    leaderUntil: NO_LEASE,
    gauge: gauge,
    app: Ready
  }

  pure def isStopped(t: Task): bool = match t {
    | Stopped => true
    | _ => false
  }

  pure def isAwaiting(t: Task): bool = match t {
    | Awaiting(p) => true
    | _ => false
  }

  pure def isDue(t: Task, at: int): bool = match t {
    | Sleeping(w) => at >= w
    | _ => false
  }

  pure def wakeAt(t: Task): int = match t {
    | Sleeping(w) => w
    | _ => -1
  }

  pure def awaitedSid(t: Task): int = match t {
    | Awaiting(p) => p.sid
    | _ => NO_SESSION
  }

  pure def awaitedSent(t: Task): int = match t {
    | Awaiting(p) => p.sent
    | _ => -1
  }

  pure def isRequest(w: Wire): bool = match w {
    | ToServer(op) => true
    | _ => false
  }

  pure def isReply(w: Wire): bool = match w {
    | ToClient(r) => true
    | _ => false
  }

  pure def requestOf(w: Wire): Op = match w {
    | ToServer(op) => op
    | _ => Ping
  }

  pure def replyOf(w: Wire): Reply = match w {
    | ToClient(r) => r
    | _ => Failed
  }

  pure def isActing(a: App): bool = match a {
    | Acting(t) => true
    | _ => false
  }

  pure def actingSince(a: App): int = match a {
    | Acting(t) => t
    | _ => -1
  }

  pure def withWire(x: Session, w: Wire): Session = { ...x, wire: w }

  pure def closedSession(x: Session): Session = { ...x, state: Closed }

  pure def droppedByClient(x: Session): Session = { ...x, clientClosed: true }

  /// A session that can still change.
  pure def isActive(x: Session): bool = x.state == Open or x.wire != Quiet

  /// The session of a client: its connection, or the session of its query in flight.
  pure def currentSid(c: Client): int =
    if (c.conn != NO_SESSION) c.conn else awaitedSid(c.task)

  pure def earliestAfter(best: int, t: int, after: int): int =
    if (t > after and t < best) t else best

  def sess(sid: int): Session =
    if (server.sessions.keys().contains(sid)) server.sessions.get(sid) else UNUSED_SESSION

  def withSession(sid: int, x: Session): Server = {
    ...server,
    sessions: server.sessions.put(sid, x)
  }

  pure def putSession(srv: Server, sid: int, x: Session): Server = {
    ...srv,
    sessions: srv.sessions.put(sid, x)
  }

  /// The client drops the connection of the session, if there is one.
  pure def dropIn(srv: Server, sid: int): Server =
    if (srv.sessions.keys().contains(sid)) putSession(srv, sid, droppedByClient(srv.sessions.get(sid)))
    else srv

  /// Postgres ends the session, which frees its lock.
  def closeOne(sid: int): Server = {
    ...server,
    sessions: server.sessions.put(sid, closedSession(sess(sid))),
    lockOwner: if (server.lockOwner == sid) NO_SESSION else server.lockOwner
  }

  /// The error path of the heartbeat: the beat keeps the connection of the
  /// session open until the next beat, gives up the lock, and waits one heartbeat.
  def failedBeat(c: Client, sid: int): Client = {
    ...c,
    conn: NO_SESSION,
    failedSid: if (PRE_FIX) NO_SESSION else sid,
    holdsLock: false,
    leaderUntil: NO_LEASE,
    task: Sleeping(now + HEARTBEAT)
  }

  /// `LeaderPgLock::is_leader`
  def isLeader(i: str): bool = now < clients.get(i).leaderUntil

  /// Postgres closes a silent session exactly at its idle deadline, so time
  /// does not pass that deadline while the session is open.
  def canAdvanceTo(t: int): bool = server.sessions.keys().forall(s =>
    server.sessions.get(s).state != Open
      or t <= server.sessions.get(s).idleSince + IDLE_TIMEOUT
  )

  /// The next time at which a timer of the model expires, or now + MAX_JUMP.
  val nextEvent: int = {
    val clientEvents = INSTANCES.fold(now + MAX_JUMP, (best, i) => {
      val c = clients.get(i)
      val b1 = earliestAfter(best, wakeAt(c.task), now)
      val b2 =
        if (isAwaiting(c.task)) earliestAfter(b1, awaitedSent(c.task) + QUERY_TIMEOUT, now)
        else b1
      val b3 = earliestAfter(earliestAfter(b2, c.leaderUntil, now), c.nextCycle, now)
      if (isActing(c.app)) earliestAfter(b3, actingSince(c.app) + MAX_ACT_DELAY, now)
      else b3
    })
    server.sessions.keys().fold(clientEvents, (best, s) => {
      val x = server.sessions.get(s)
      if (x.state == Open) earliestAfter(best, x.idleSince + IDLE_TIMEOUT, now) else best
    })
  }

  /// The sessions that can still change, and NO_SESSION so that the set is
  /// never empty.
  val activeSids: Set[int] =
    server.sessions.keys().filter(s => isActive(server.sessions.get(s))).union(Set(NO_SESSION))

  // ---------------------------------------------------------------------
  // Time
  // ---------------------------------------------------------------------

  action advanceTo(t: int): bool = all {
    t > now,
    canAdvanceTo(t),
    now' = t,
    clients' = clients,
    server' = server,
    ghost' = ghost
  }

  /// Time passes. A task can run late, so its timers do not stop the time.
  action tick(d: int): bool = advanceTo(now + d)

  /// Time passes up to the next timer.
  action tickToNextEvent = advanceTo(nextEvent)

  // ---------------------------------------------------------------------
  // Heartbeat (`LeaderPgLock`, `Session`)
  // ---------------------------------------------------------------------

  /// The heartbeat wakes up, closes the connection of the last failed query,
  /// and sends its query (`Session::beat`). Without a connection it connects
  /// first, on a new session.
  action beginBeat(i: str): bool = {
    val c = clients.get(i)
    val reuse = c.conn != NO_SESSION
    val sid = if (reuse) c.conn else server.nextSid
    val op = if (c.holdsLock) Ping else TryLock
    val created = {
      owner: i,
      state: Connecting,
      idleSince: now,
      clientClosed: false,
      wire: ToServer(TryLock)
    }
    val session = if (reuse) withWire(sess(sid), ToServer(op)) else created
    val dropped = dropIn(server, c.failedSid)
    all {
      isDue(c.task, now),
      clients' = clients.set(i, {
        ...c,
        conn: NO_SESSION,
        failedSid: NO_SESSION,
        task: Awaiting({ sid: sid, sent: now })
      }),
      server' = {
        ...dropped,
        sessions: dropped.sessions.put(sid, session),
        nextSid: if (reuse) server.nextSid else server.nextSid + 1
      },
      now' = now,
      ghost' = ghost
    }
  }

  /// The reply reaches the heartbeat. The heartbeat publishes the lease
  /// (`sent + LEADER_FOR`) and sleeps. A taken lock starts a new term.
  action clientReceive(i: str): bool = {
    val c = clients.get(i)
    val sid = awaitedSid(c.task)
    val x = sess(sid)
    val reply = replyOf(x.wire)
    val locked = match reply {
      | Locked(b) => b
      | PingOk => true
      | Failed => false
    }
    val leaseEnd = awaitedSent(c.task) + LEADER_FOR
    val succeeded = {
      ...c,
      conn: sid,
      holdsLock: locked,
      term: if (locked and not(c.holdsLock)) c.term + 1 else c.term,
      leaderUntil: if (locked) leaseEnd else NO_LEASE,
      task: Sleeping(now + (if (locked) HEARTBEAT else FOLLOWER_POLL))
    }
    val updated = if (reply == Failed) failedBeat(c, sid) else succeeded
    val dropped = if (reply == Failed and PRE_FIX) droppedByClient(x) else x
    val nowLeads = locked and now < leaseEnd
    all {
      isAwaiting(c.task),
      isReply(x.wire),
      clients' = clients.set(i, updated),
      server' = withSession(sid, withWire(dropped, Quiet)),
      ghost' = { ...ghost, everLed: if (nowLeads) ghost.everLed.union(Set(i)) else ghost.everLed },
      now' = now
    }
  }

  /// The query takes longer than QUERY_TIMEOUT. The connection stays open.
  action clientTimeout(i: str): bool = {
    val c = clients.get(i)
    all {
      isAwaiting(c.task),
      now >= awaitedSent(c.task) + QUERY_TIMEOUT,
      clients' = clients.set(i, failedBeat(c, awaitedSid(c.task))),
      server' = if (PRE_FIX) dropIn(server, awaitedSid(c.task)) else server,
      now' = now,
      ghost' = ghost
    }
  }

  // ---------------------------------------------------------------------
  // Postgres and the network
  // ---------------------------------------------------------------------

  /// Postgres runs the query that reached it. A query on a closed session fails.
  /// Advisory locks are per session: a second session of the owner fails too.
  action serverHandle(sid: int): bool = {
    val x = sess(sid)
    val op = requestOf(x.wire)
    val alive = x.state == Connecting or x.state == Open
    val lockFree = server.lockOwner == NO_SESSION or server.lockOwner == sid
    val reply = if (not(alive)) Failed else if (op == Ping) PingOk else Locked(lockFree)
    val takes = alive and op == TryLock and lockFree
    val handled = {
      ...x,
      state: if (alive) Open else x.state,
      idleSince: if (alive) now else x.idleSince,
      wire: ToClient(reply)
    }
    all {
      isRequest(x.wire),
      server' = {
        ...server,
        sessions: server.sessions.put(sid, handled),
        lockOwner: if (takes) sid else server.lockOwner
      },
      now' = now,
      clients' = clients,
      ghost' = ghost
    }
  }

  /// Postgres closes each session that stayed silent for IDLE_TIMEOUT
  /// (`idle_session_timeout`).
  action serverTimeouts = {
    val due = server.sessions.keys().filter(s =>
      server.sessions.get(s).state == Open
        and now >= server.sessions.get(s).idleSince + IDLE_TIMEOUT
    )
    all {
      due.size() > 0,
      server' = {
        ...server,
        sessions: server.sessions.keys().mapBy(s =>
          if (due.contains(s)) closedSession(server.sessions.get(s)) else server.sessions.get(s)
        ),
        lockOwner: if (due.contains(server.lockOwner)) NO_SESSION else server.lockOwner
      },
      now' = now,
      clients' = clients,
      ghost' = ghost
    }
  }

  /// Postgres sees that the client closed the connection and ends the session.
  /// TCP delivers data before the close, so a query in flight runs first.
  action serverNoticesClientGone(sid: int): bool = {
    val x = sess(sid)
    all {
      x.clientClosed,
      x.state == Open,
      not(isRequest(x.wire)),
      server' = closeOne(sid),
      now' = now,
      clients' = clients,
      ghost' = ghost
    }
  }

  /// Postgres ends a session on its own. The client sees it at its next query.
  action serverKillsSession(sid: int): bool = all {
    sess(sid).state == Open,
    server' = closeOne(sid),
    now' = now,
    clients' = clients,
    ghost' = ghost
  }

  /// The network loses the message in flight, for example in a partition.
  action loseMessage(sid: int): bool = {
    val x = sess(sid)
    all {
      x.wire != Quiet,
      server' = withSession(sid, withWire(x, Quiet)),
      now' = now,
      clients' = clients,
      ghost' = ghost
    }
  }

  // ---------------------------------------------------------------------
  // Tracker and run loop (`LeaderLockTracker`, autopilot `run_forever`)
  // ---------------------------------------------------------------------

  /// Once per block the run loop calls `LeaderLockTracker::update`. A leader
  /// sends the next auction, as a delta on its previous auction if it has one.
  /// A follower resets the delta state. A new term counts as a follower once.
  action appUpdate(i: str): bool = {
    val c = clients.get(i)
    val term = if (isLeader(i)) c.term else NO_TERM
    val wasLeader = c.lastTerm != NO_TERM
    val retaken = not(PRE_FIX) and wasLeader and term != NO_TERM and term != c.lastTerm
    val leads = term != NO_TERM and not(retaken)
    val gauge =
      if (leads and not(wasLeader)) 1
      else if (not(leads) and wasLeader) 0
      else c.gauge
    val stale = leads and c.hasDeltaBase and ghost.lastSender != i
    all {
      not(isStopped(c.task)),
      c.app == Ready,
      now >= c.nextCycle,
      clients' = clients.set(i, {
        ...c,
        lastTerm: if (leads) term else NO_TERM,
        gauge: gauge,
        hasDeltaBase: leads,
        nextCycle: now + CYCLE,
        app: if (leads) Solving else Ready
      }),
      ghost' = {
        ...ghost,
        lastSender: if (leads) i else ghost.lastSender,
        staleDelta: ghost.staleDelta or stale
      },
      now' = now,
      server' = server
    }
  }

  /// The run loop checks `is_leader` right before a leader-only action.
  action appCheck(i: str): bool = {
    val c = clients.get(i)
    all {
      c.app == Solving,
      clients' = clients.set(i, { ...c, app: if (isLeader(i)) Acting(now) else Ready }),
      now' = now,
      server' = server,
      ghost' = ghost
    }
  }

  /// The leader-only action occurs, less than MAX_ACT_DELAY after the check.
  action appEffect(i: str): bool = {
    val c = clients.get(i)
    val otherLeads = INSTANCES.exists(j => j != i and isLeader(j))
    all {
      isActing(c.app),
      now < actingSince(c.app) + MAX_ACT_DELAY,
      clients' = clients.set(i, { ...c, app: Ready }),
      ghost' = { ...ghost, effectWhileOtherLeads: ghost.effectWhileOtherLeads or otherLeads },
      now' = now,
      server' = server
    }
  }

  /// The model limits the delay of an action. An action after the limit does not occur.
  action appGiveUp(i: str): bool = {
    val c = clients.get(i)
    all {
      isActing(c.app),
      now >= actingSince(c.app) + MAX_ACT_DELAY,
      clients' = clients.set(i, { ...c, app: Ready }),
      now' = now,
      server' = server,
      ghost' = ghost
    }
  }

  /// The run loop ends and calls `LeaderLockTracker::release`. It sets the gauge
  /// to 0 if the last `update` or `is_leader()` saw a lead, then it closes the sessions.
  action shutdown(i: str): bool = {
    val c = clients.get(i)
    val led = (not(PRE_FIX) and c.lastTerm != NO_TERM) or isLeader(i)
    all {
      not(isStopped(c.task)),
      c.app == Ready,
      clients' = clients.set(i, stoppedClient(c, if (led) 0 else c.gauge)),
      server' = dropIn(dropIn(server, currentSid(c)), c.failedSid),
      now' = now,
      ghost' = ghost
    }
  }

  /// The process stops at once. Its metrics stop with it.
  action crash(i: str): bool = {
    val c = clients.get(i)
    all {
      not(isStopped(c.task)),
      clients' = clients.set(i, stoppedClient(c, 0)),
      server' = dropIn(dropIn(server, currentSid(c)), c.failedSid),
      now' = now,
      ghost' = ghost
    }
  }

  /// A new process starts with the same name.
  action restart(i: str): bool = all {
    isStopped(clients.get(i).task),
    clients' = clients.set(i, freshClient(now)),
    now' = now,
    server' = server,
    ghost' = ghost
  }

  // ---------------------------------------------------------------------
  // Initial state and step
  // ---------------------------------------------------------------------

  action init = all {
    now' = 0,
    clients' = INSTANCES.mapBy(i => freshClient(0)),
    server' = { sessions: Map(), lockOwner: NO_SESSION, nextSid: 0 },
    ghost' = {
      lastSender: NOBODY,
      staleDelta: false,
      effectWhileOtherLeads: false,
      everLed: Set()
    }
  }

  action step = {
    nondet i = INSTANCES.oneOf()
    nondet sid = activeSids.oneOf()
    nondet d = 1.to(MAX_JUMP).oneOf()
    nondet coin = 1.to(FAULT_ODDS).oneOf()
    val fault = coin == 1
    any {
      tick(d),
      tickToNextEvent,
      beginBeat(i),
      clientReceive(i),
      clientTimeout(i),
      serverHandle(sid),
      serverTimeouts,
      serverNoticesClientGone(sid),
      appUpdate(i),
      appCheck(i),
      appEffect(i),
      appGiveUp(i),
      restart(i),
      all { fault, loseMessage(sid) },
      all { fault, shutdown(i) },
      all { fault, crash(i) },
      all { fault, SERVER_KILLS, serverKillsSession(sid) }
    }
  }

  // ---------------------------------------------------------------------
  // Properties that must hold
  // ---------------------------------------------------------------------

  /// At most one instance may act as the leader at a time.
  val MutualExclusion: bool = INSTANCES.forall(i =>
    INSTANCES.forall(j => i == j or not(isLeader(i) and isLeader(j)))
  )

  def leaderHoldsLock(i: str): bool = {
    val sid = currentSid(clients.get(i))
    not(isLeader(i))
      or (sid != NO_SESSION and server.lockOwner == sid and sess(sid).state == Open)
  }

  /// The session of a leader is open and holds the lock in Postgres.
  val LeaderHoldsServerLock: bool = INSTANCES.forall(i => leaderHoldsLock(i))

  def leaseBeforeActivity(i: str): bool = {
    val c = clients.get(i)
    not(isLeader(i)) or c.leaderUntil - LEADER_FOR <= sess(currentSid(c)).idleSince
  }

  /// A lease starts no later than the last query that Postgres ran on the
  /// session. Thus Postgres frees the lock no earlier than the lease end
  /// + IDLE_TIMEOUT - LEADER_FOR.
  val LeaseStartsBeforeServerActivity: bool = INSTANCES.forall(i => leaseBeforeActivity(i))

  /// The heartbeat holds the lock only on a session that it has.
  val HoldsLockOnlyWithSession: bool = INSTANCES.forall(i =>
    not(clients.get(i).holdsLock) or currentSid(clients.get(i)) != NO_SESSION
  )

  /// The gauge shows the result of the last `update` call.
  val GaugeMatchesTracker: bool = INSTANCES.forall(i =>
    isStopped(clients.get(i).task)
      or clients.get(i).gauge == (if (clients.get(i).lastTerm != NO_TERM) 1 else 0)
  )

  /// No instance sends a delta on an auction that another instance replaced:
  /// a lock lost and taken back between two `update` calls ends the old term.
  val NoStaleDelta: bool = not(ghost.staleDelta)

  /// A leader-only action that occurs less than MAX_ACT_DELAY (at most
  /// HEARTBEAT) after its check occurs before another instance leads.
  val NoEffectWhileOtherLeads: bool = not(ghost.effectWhileOtherLeads)

  /// A released instance shows 0 on the gauge.
  val StoppedGaugeIsZero: bool = INSTANCES.forall(i =>
    not(isStopped(clients.get(i).task)) or clients.get(i).gauge == 0
  )

  val Safety: bool = and {
    MutualExclusion,
    LeaderHoldsServerLock,
    LeaseStartsBeforeServerActivity,
    HoldsLockOnlyWithSession,
    GaugeMatchesTracker,
    NoStaleDelta,
    NoEffectWhileOtherLeads,
    StoppedGaugeIsZero
  }

  // ---------------------------------------------------------------------
  // Witnesses. A violation shows that the model can get to the state.
  // ---------------------------------------------------------------------

  /// Violated when an instance becomes the leader.
  val NoLeader: bool = ghost.everLed.size() == 0

  /// Violated when the lock goes from one instance to another.
  val NoHandover: bool = ghost.everLed.size() < 2
}

/// The timings of the code in ticks of 200 ms (IDLE_TIMEOUT = 10 s).
module leader_lock_prod {
  import leader_lock(
    INSTANCES = Set("a", "b", "c"),
    IDLE_TIMEOUT = 50,
    HEARTBEAT = 10,
    FOLLOWER_POLL = 1,
    QUERY_TIMEOUT = 25,
    LEADER_FOR = 40,
    MAX_ACT_DELAY = 10,
    CYCLE = 60,
    MAX_JUMP = 10,
    SERVER_KILLS = false,
    PRE_FIX = false,
    FAULT_ODDS = 20
  ).*
}

/// Short timings with the same shares as the code, for fast runs.
module leader_lock_small {
  import leader_lock(
    INSTANCES = Set("a", "b"),
    IDLE_TIMEOUT = 10,
    HEARTBEAT = 2,
    FOLLOWER_POLL = 1,
    QUERY_TIMEOUT = 5,
    LEADER_FOR = 8,
    MAX_ACT_DELAY = 2,
    CYCLE = 12,
    MAX_JUMP = 3,
    SERVER_KILLS = false,
    PRE_FIX = false,
    FAULT_ODDS = 10
  ).*
}

/// Postgres can end sessions on its own. MutualExclusion fails.
module leader_lock_server_kills {
  import leader_lock(
    INSTANCES = Set("a", "b"),
    IDLE_TIMEOUT = 10,
    HEARTBEAT = 2,
    FOLLOWER_POLL = 1,
    QUERY_TIMEOUT = 5,
    LEADER_FOR = 8,
    MAX_ACT_DELAY = 2,
    CYCLE = 12,
    MAX_JUMP = 3,
    SERVER_KILLS = true,
    PRE_FIX = false,
    FAULT_ODDS = 10
  ).*
}

/// The lease is longer than the idle timeout. MutualExclusion fails.
/// With LEADER_FOR = IDLE_TIMEOUT it holds.
module leader_lock_long_lease {
  import leader_lock(
    INSTANCES = Set("a", "b"),
    IDLE_TIMEOUT = 10,
    HEARTBEAT = 2,
    FOLLOWER_POLL = 1,
    QUERY_TIMEOUT = 5,
    LEADER_FOR = 11,
    MAX_ACT_DELAY = 2,
    CYCLE = 12,
    MAX_JUMP = 3,
    SERVER_KILLS = false,
    PRE_FIX = false,
    FAULT_ODDS = 10
  ).*
}

/// Fixed scenarios. Each one follows a test of the crate or shows a known gap.
module leader_lock_tests {
  import leader_lock(
    INSTANCES = Set("a", "b"),
    IDLE_TIMEOUT = 10,
    HEARTBEAT = 2,
    FOLLOWER_POLL = 1,
    QUERY_TIMEOUT = 5,
    LEADER_FOR = 8,
    MAX_ACT_DELAY = 2,
    CYCLE = 12,
    MAX_JUMP = 3,
    SERVER_KILLS = false,
    PRE_FIX = false,
    FAULT_ODDS = 10
  ).*

  /// At time 0, "a" takes the lock on session 0. "b" tries on session 1 and fails.
  run aLeads =
    init
      .then(beginBeat("a"))
      .then(serverHandle(0))
      .then(clientReceive("a"))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .expect(isLeader("a") and not(isLeader("b")) and Safety)

  /// The pings keep the lock with "a" for longer than the idle timeout.
  run heartbeatsKeepTheLockTest =
    aLeads
      .then(10.reps(k =>
        tick(2)
          .then(beginBeat("a"))
          .then(serverHandle(0))
          .then(clientReceive("a"))
          .then(beginBeat("b"))
          .then(serverHandle(1))
          .then(clientReceive("b"))
          .expect(isLeader("a") and not(isLeader("b")) and Safety)
      ))

  /// `postgres_silent_leader_loses_the_lock`: "a" stops its pings. Its lease ends
  /// at 8, Postgres closes its session at 10, and "b" takes the lock at 11.
  run silentLeaderLosesTheLockTest =
    aLeads
      .then(10.reps(k =>
        tick(1)
          .then(beginBeat("b"))
          .then(serverHandle(1))
          .then(clientReceive("b"))
          .expect(not(isLeader("b")) and Safety)
      ))
      .expect(now == 10 and not(isLeader("a")))
      .then(serverTimeouts)
      .then(tick(1))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .expect(isLeader("b") and Safety)

  /// `postgres_released_lock_passes_to_the_follower`
  run releasedLockPassesToTheFollowerTest =
    aLeads
      .then(shutdown("a"))
      .then(serverNoticesClientGone(0))
      .then(tick(1))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .expect(isLeader("b") and Safety)

  /// Postgres ends the session of "a" (the e2e test does it with
  /// `pg_terminate_backend`). Both instances lead until the next ping of "a" fails.
  run killedSessionGivesTwoLeadersTest =
    aLeads
      .then(serverKillsSession(0))
      .then(tick(1))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .expect(isLeader("a") and isLeader("b") and not(MutualExclusion))
      .then(tick(1))
      .then(beginBeat("a"))
      .then(serverHandle(0))
      .then(clientReceive("a"))
      .expect(not(isLeader("a")) and isLeader("b") and MutualExclusion)

  /// The ping of "a" times out right after its check. Its connection stays
  /// open, so the lock stays with "a" until its next beat, after its action.
  run failedPingKeepsTheLockForOneHeartbeatTest =
    aLeads
      .then(appUpdate("a"))
      .then(tick(2))
      .then(beginBeat("a"))
      .then(loseMessage(0))
      .then(tick(5))
      .then(appCheck("a"))
      .expect(isActing(clients.get("a").app))
      .then(clientTimeout("a"))
      .expect(not(isLeader("a")) and not(sess(0).clientClosed) and server.lockOwner == 0)
      // "b" cannot take the lock yet
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .then(appEffect("a"))
      .expect(not(isLeader("b")) and Safety)
      // at its next beat "a" closes the old connection, and the lock moves
      .then(tick(2))
      .then(beginBeat("a"))
      .then(serverNoticesClientGone(0))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .expect(isLeader("b") and Safety)

  /// "a" sends an auction, loses the lock to "b", and takes it back before its
  /// next `update`. The new term makes that `update` return false once, so
  /// "a" resets its delta state. The next `update` starts the new term.
  run lockLostAndRetakenEndsTheTermTest =
    aLeads
      .then(appUpdate("a"))
      .then(appCheck("a"))
      .then(appEffect("a"))
      // "a" loses the lock
      .then(tick(2))
      .then(beginBeat("a"))
      .then(loseMessage(0))
      .then(tick(5))
      .then(clientTimeout("a"))
      .then(tick(2))
      .then(beginBeat("a"))
      .then(serverNoticesClientGone(0))
      // "b" takes it and sends an auction, "a" fails to take it
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .then(serverHandle(2))
      .then(clientReceive("a"))
      .then(appUpdate("b"))
      // "b" loses the lock
      .then(tick(2))
      .then(beginBeat("b"))
      .then(loseMessage(1))
      .then(tick(5))
      .then(clientTimeout("b"))
      .then(tick(2))
      .then(beginBeat("b"))
      .then(serverNoticesClientGone(1))
      // "a" takes it back on session 2, in term 2
      .then(beginBeat("a"))
      .then(serverHandle(2))
      .then(clientReceive("a"))
      .then(appUpdate("a"))
      .expect(isLeader("a") and clients.get("a").lastTerm == NO_TERM and Safety)
      // "a" keeps the lock until its next cycle, which starts term 2
      .then(6.reps(k =>
        tick(2)
          .then(beginBeat("a"))
          .then(serverHandle(2))
          .then(clientReceive("a"))
      ))
      .then(appUpdate("a"))
      .expect(clients.get("a").lastTerm == 2 and Safety)

  /// The lease of "a" ends after its last `update`. At shutdown `release` sees
  /// the term of that `update`, so it sets the gauge to 0.
  run releaseAfterLapseClearsTheGaugeTest =
    aLeads
      .then(appUpdate("a"))
      .then(appCheck("a"))
      .then(appEffect("a"))
      .then(tick(3))
      .then(tick(3))
      .then(tick(3))
      .expect(not(isLeader("a")))
      .then(shutdown("a"))
      .expect(StoppedGaugeIsZero and Safety)
}

/// The scenarios of the fixed bugs on the lock before its fixes. Each run
/// ends in a state that violates `Safety`.
module leader_lock_pre_fix_tests {
  import leader_lock(
    INSTANCES = Set("a", "b"),
    IDLE_TIMEOUT = 10,
    HEARTBEAT = 2,
    FOLLOWER_POLL = 1,
    QUERY_TIMEOUT = 5,
    LEADER_FOR = 8,
    MAX_ACT_DELAY = 2,
    CYCLE = 12,
    MAX_JUMP = 3,
    SERVER_KILLS = false,
    PRE_FIX = true,
    FAULT_ODDS = 10
  ).*

  run aLeads =
    init
      .then(beginBeat("a"))
      .then(serverHandle(0))
      .then(clientReceive("a"))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .expect(isLeader("a") and not(isLeader("b")))

  /// The ping of "a" times out right after its check. Its connection closes
  /// at once, "b" takes the lock, and then the action of "a" occurs.
  run failedPingClosesTheConnectionTest =
    aLeads
      .then(appUpdate("a"))
      .then(tick(2))
      .then(beginBeat("a"))
      .then(loseMessage(0))
      .then(tick(5))
      .then(appCheck("a"))
      .then(clientTimeout("a"))
      .then(serverNoticesClientGone(0))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .then(appEffect("a"))
      .expect(isLeader("b") and not(NoEffectWhileOtherLeads))

  /// "a" loses the lock to "b" and takes it back between two `update` calls.
  /// The second `update` sees no change, so "a" sends a delta on its old
  /// auction, which the auction of "b" replaced.
  run lockLostAndRetakenSendsAStaleDeltaTest =
    aLeads
      .then(appUpdate("a"))
      .then(appCheck("a"))
      .then(appEffect("a"))
      .then(tick(2))
      .then(beginBeat("a"))
      .then(loseMessage(0))
      .then(tick(5))
      .then(clientTimeout("a"))
      .then(serverNoticesClientGone(0))
      .then(beginBeat("b"))
      .then(serverHandle(1))
      .then(clientReceive("b"))
      .then(appUpdate("b"))
      .then(tick(2))
      .then(beginBeat("b"))
      .then(loseMessage(1))
      .then(tick(5))
      .then(clientTimeout("b"))
      .then(serverNoticesClientGone(1))
      .then(beginBeat("a"))
      .then(serverHandle(2))
      .then(clientReceive("a"))
      .then(appUpdate("a"))
      .expect(not(NoStaleDelta))

  /// The lease of "a" ends after its last `update`, so `release` sees no
  /// lead and the gauge stays at 1.
  run releaseAfterLapseKeepsTheGaugeTest =
    aLeads
      .then(appUpdate("a"))
      .then(appCheck("a"))
      .then(appEffect("a"))
      .then(tick(3))
      .then(tick(3))
      .then(tick(3))
      .then(shutdown("a"))
      .expect(not(StoppedGaugeIsZero))
}
