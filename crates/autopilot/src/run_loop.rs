use {
    crate::{
        domain::{
            self,
            competition::{
                self,
                Solution,
                Unscored,
                winner_selection::{self, Ranking},
            },
        },
        infra::{
            self,
            solvers::dto::{reveal, settle, solve},
        },
        maintenance::{MaintenanceSync, SyncTarget},
        run::Liveness,
        settle_call::{self, SettleCall, SettleError},
        shutdown_controller::ShutdownController,
        solvable_orders::SolvableOrdersCache,
    },
    ::observe::metrics,
    ::winner_selection::state::RankedItem,
    alloy::primitives::B256,
    anyhow::{Context, Result},
    chrono::{DateTime, Utc},
    configs::canonical_batch::CanonicalBatchInterval,
    database::order_events::OrderEventLabel,
    eth_domain_types::Address,
    ethrpc::block_stream::{BlockInfo, CurrentBlockWatcher},
    futures::{StreamExt, TryFutureExt},
    itertools::Itertools,
    leader_lock::LeaderLockTracker,
    num::ToPrimitive,
    rand::seq::SliceRandom,
    shared::token_list::AutoUpdatingTokenList,
    std::{
        collections::{HashMap, HashSet},
        num::NonZeroUsize,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    },
    tracing::{Instrument, instrument},
};

pub struct Config {
    pub submission_deadline: u64,
    pub max_settlement_transaction_wait: Duration,
    pub min_solve_time: Duration,
    pub sync_solve_deadline_to_blockchain: Option<SlotConfig>,
    /// How much time past observing the current block the runloop is
    /// allowed to start before it has to re-synchronize to the blockchain
    /// by waiting for the next block to appear.
    pub max_run_loop_delay: Duration,
    pub max_winners_per_auction: NonZeroUsize,
    pub max_solutions_per_solver: NonZeroUsize,
    pub enable_leader_lock: bool,
    pub auction_delta_checkpoint_interval: Duration,
    /// `None` when canonical batches are off.
    pub canonical_batch_interval: Option<CanonicalBatchInterval>,
}

impl From<configs::autopilot::run_loop::RunLoopConfig> for Config {
    fn from(value: configs::autopilot::run_loop::RunLoopConfig) -> Self {
        Self {
            submission_deadline: value.submission_deadline,
            max_settlement_transaction_wait: value.max_settlement_transaction_wait,
            min_solve_time: value.min_solve_time,
            max_run_loop_delay: value.max_delay,
            max_winners_per_auction: value.max_winners_per_auction,
            max_solutions_per_solver: value.max_solutions_per_solver,
            enable_leader_lock: value.enable_leader_lock,
            auction_delta_checkpoint_interval: value.auction_delta_checkpoint_interval,
            canonical_batch_interval: value.canonical_batch_interval,
            sync_solve_deadline_to_blockchain: value.sync_solve_deadline_to_blockchain.map(|cfg| {
                SlotConfig {
                    slot_length: cfg.slot_length,
                    tx_propagation_latency: cfg.tx_propagation_latency,
                    consecutive_skips_before_forcing: cfg.consecutive_skips_before_forcing,
                }
            }),
        }
    }
}

/// Specifies the timing of the block timings of PoS chains
/// and how to synchronize tx submission to it.
pub struct SlotConfig {
    pub slot_length: Duration,
    pub tx_propagation_latency: Duration,
    /// How many auctions may be skipped for starting too late before late
    /// auctions get forced (solved anyway) until the run loop is back on
    /// schedule.
    pub consecutive_skips_before_forcing: u32,
}

pub struct Probes {
    pub liveness: Arc<Liveness>,
    pub startup: Arc<Option<AtomicBool>>,
}

/// The auction sent to the delta drivers in the previous run, and when the
/// last full auction (checkpoint) was sent to them.
struct DeltaState {
    previous_auction: Option<Arc<domain::Auction>>,
    last_checkpoint: Option<Instant>,
    interval: Duration,
}

impl DeltaState {
    fn new(interval: Duration) -> Self {
        Self {
            previous_auction: Default::default(),
            last_checkpoint: Default::default(),
            interval,
        }
    }

    /// Resets `previous_auction` and `last_checkpoint` to their default values.
    fn reset(&mut self) {
        self.previous_auction = Default::default();
        self.last_checkpoint = Default::default();
    }

    /// Returns the auction to diff `auction` against, and stores `auction`
    /// to be diffed against in the next cycle. A delta is always relative to
    /// the auction sent immediately before it.
    ///
    /// Returns `None` when a full auction (checkpoint) is due instead: on the
    /// very first auction and on the first auction that starts once `interval`
    /// passed since the last checkpoint.
    fn advance(
        &mut self,
        now: Instant,
        auction: &Arc<domain::Auction>,
    ) -> Option<Arc<domain::Auction>> {
        let previous = self.previous_auction.replace(auction.clone());
        match (previous, self.last_checkpoint) {
            (Some(previous), Some(checkpoint))
                if now.duration_since(checkpoint) < self.interval =>
            {
                Some(previous)
            }
            _ => {
                self.last_checkpoint = Some(now);
                None
            }
        }
    }
}

pub struct RunLoop {
    config: Config,
    eth: infra::Ethereum,
    persistence: infra::Persistence,
    solvable_orders_cache: Arc<SolvableOrdersCache>,
    trusted_tokens: AutoUpdatingTokenList,
    probes: Probes,
    /// Maintenance tasks that should run before every runloop to have
    /// the most recent data available.
    maintenance: MaintenanceSync,
    winner_selection: winner_selection::Arbitrator,
    /// Notifier that wakes the main loop on new blocks or orders
    wake_notify: Arc<tokio::sync::Notify>,

    /// State for building delta requests for drivers that opted into
    /// incremental auctions.
    delta_state: std::sync::Mutex<DeltaState>,

    /// Drivers that do NOT support delta auctions
    drivers: Vec<Arc<infra::Driver>>,
    /// Sends `/settle` calls to drivers and waits for the resulting
    /// transaction to be mined.
    settle_coordinator: Arc<SettleCall>,
    /// Signs the `BufferManagerWrapper` authorization of each winner, if
    /// settlements go through it.
    buffer_manager: Option<Arc<infra::BufferManager>>,
}

impl RunLoop {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        eth: infra::Ethereum,
        persistence: infra::Persistence,
        drivers: Vec<Arc<infra::Driver>>,
        solvable_orders_cache: Arc<SolvableOrdersCache>,
        trusted_tokens: AutoUpdatingTokenList,
        probes: Probes,
        maintenance: MaintenanceSync,
        wake_runloop: Arc<tokio::sync::Notify>,
        settle_coordinator: Arc<SettleCall>,
        buffer_manager: Option<Arc<infra::BufferManager>>,
    ) -> Self {
        let max_winners = config.max_winners_per_auction.get();
        let weth = eth.contracts().wrapped_native_token();

        Self::spawn_block_listener(eth.current_block().clone(), wake_runloop.clone());

        Self {
            delta_state: std::sync::Mutex::new(DeltaState::new(
                config.auction_delta_checkpoint_interval,
            )),
            config,
            eth,
            persistence,
            solvable_orders_cache,
            trusted_tokens,
            probes,
            maintenance,
            winner_selection: winner_selection::Arbitrator::new(max_winners, weth),
            wake_notify: wake_runloop,
            drivers,
            settle_coordinator,
            buffer_manager,
        }
    }

    pub async fn run_forever(self, mut control: ShutdownController) {
        let mut last_auction = None;
        let mut last_block = None;
        // Auctions skipped for starting too late since the last auction that
        // was solved on time. Once it reaches the maximum, late auctions
        // get forced until an auction is on time again.
        let mut auction_skips_since_on_time = 0;

        let self_arc = Arc::new(self);
        let leader = self_arc
            .config
            .enable_leader_lock
            .then(|| self_arc.persistence.leader("autopilot_startup".to_string()));
        let mut leader_lock_tracker = LeaderLockTracker::new(leader);

        while !control.should_shutdown() {
            // Wait for notify about some significant state change (e.g. new
            // order, new block). We only update the cache afterwards to update
            // to the most recent state.
            self_arc.wake_notify.notified().await;
            let start_block = self_arc.wait_until_auction_start(&last_block).await;
            self_arc
                .update_caches(start_block, leader_lock_tracker.is_leader())
                .await;

            // caches are warmed up, we're ready to do leader work
            if let Some(startup) = self_arc.probes.startup.as_ref() {
                startup.store(true, Ordering::Release);
            }

            // the lock can be lost during the wait for the block, so decide
            // after it
            if !leader_lock_tracker.update() {
                // While not leading another instance sends the auctions, so
                // the previous auction this instance recorded is not the one
                // the drivers received; ensure we start from a checkpoint when
                // leadership is (re)gained.
                self_arc.delta_state.lock().unwrap().reset();
                auction_skips_since_on_time = 0;
                // only the leader is supposed to run the auctions
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }

            if let Some(auction) = self_arc
                .next_auction(start_block, &mut last_auction, &mut last_block)
                .await
            {
                let auction_id = auction.id;
                let solve_deadline = match self_arc.schedule_auction(auction_skips_since_on_time) {
                    Schedule::OnTime(deadline) => {
                        auction_skips_since_on_time = 0;
                        deadline
                    }
                    Schedule::Forced(deadline) => {
                        // Not resetting the counter: late auctions keep getting
                        // forced until one is on time again.
                        tracing::info!(
                            auction_id,
                            auction_skips_since_on_time,
                            %deadline,
                            "not enough time to solve before next block but too many auctions \
                             were skipped, forcing auction targeting the block after"
                        );
                        Metrics::get().forced_auctions.inc();
                        deadline
                    }
                    Schedule::Skip { missed_by } => {
                        tracing::info!(
                            auction_id,
                            ?missed_by,
                            "skipping auction, not enough time to solve before next block"
                        );
                        Metrics::get().skipped_auctions.inc();
                        auction_skips_since_on_time += 1;
                        // A skip gives up the rest of the slot. Without this a
                        // new order could wake the loop while the same block is
                        // still current and force a late auction right away.
                        // Comparing timestamps (not numbers or hashes) resumes
                        // on the next slot even if a reorg replaced the block.
                        let _ = self_arc
                            .eth
                            .current_block()
                            .clone()
                            .wait_for(|block| block.timestamp > start_block.timestamp)
                            .await;
                        continue;
                    }
                };
                self_arc
                    .single_run(&auction, start_block, solve_deadline, &leader_lock_tracker)
                    .instrument(tracing::info_span!("auction", auction_id))
                    .await
            }
        }
        leader_lock_tracker.release().await;
    }

    /// Spawns a background task that listens for new blocks from the
    /// blockchain.
    fn spawn_block_listener(
        current_block: ethrpc::block_stream::CurrentBlockWatcher,
        notify: Arc<tokio::sync::Notify>,
    ) {
        tokio::spawn(async move {
            loop {
                ethrpc::block_stream::next_block(&current_block).await;
                tracing::debug!("received new block");
                notify.notify_one();
            }
        });
    }

    fn schedule_auction(&self, auction_skips_since_on_time: u32) -> Schedule {
        let now = chrono::Utc::now();
        let last_block = *self.eth.current_block().borrow();
        schedule_auction_impl(
            now,
            last_block,
            self.config.min_solve_time,
            self.config.sync_solve_deadline_to_blockchain.as_ref(),
            auction_skips_since_on_time,
        )
    }

    #[instrument(skip_all)]
    async fn wait_until_auction_start(&self, prev_block: &Option<B256>) -> BlockInfo {
        let current_block = *self.eth.current_block().borrow();
        let time_since_last_block = current_block.observed_at.elapsed();
        if time_since_last_block > self.config.max_run_loop_delay {
            if prev_block.is_some_and(|prev_block| prev_block != current_block.hash) {
                // don't emit warning if we finished prev run loop within the
                // same block
                tracing::warn!(
                    missed_by = ?time_since_last_block - self.config.max_run_loop_delay,
                    "missed optimal auction start, wait for new block"
                );
            }
            ethrpc::block_stream::next_block(self.eth.current_block()).await
        } else {
            current_block
        }
    }

    #[instrument(skip_all)]
    async fn update_caches(&self, auction_block: BlockInfo, is_leader: bool) {
        {
            let _timer = Metrics::get().service_maintenance_time.start_timer();
            self.maintenance
                .wait_until_block_processed(SyncTarget::PartiallyProcessed(auction_block.number))
                .await;
        }

        if is_leader {
            self.schedule_wait_for_cow_orders().await;
        }

        match self
            .solvable_orders_cache
            .update(auction_block.number, is_leader)
            .await
        {
            Ok(()) => {
                tracing::trace!("solvable orders cache updated");
                self.solvable_orders_cache.track_auction_update("success");
            }
            Err(err) => {
                self.solvable_orders_cache.track_auction_update("failure");
                tracing::warn!(?err, "failed to update auction");
            }
        }
    }

    /// Sets `valid_from` of the wait-for-CoW orders this instance sees for the
    /// first time: to the next canonical batch, or to now when canonical
    /// batches are off.
    ///
    /// It runs right before the solvable orders are read, on the same clock.
    /// So an order seen before a batch time is in the first auction built
    /// after it, together with every other order waiting for that batch, and
    /// an order first seen after the batch was built waits for the next one.
    async fn schedule_wait_for_cow_orders(&self) {
        let now = model::time::now_in_epoch_seconds();
        let (valid_from, schedule) = match self.config.canonical_batch_interval {
            Some(interval) => (interval.next_batch(now), "canonical_batch"),
            None => (now, "immediate"),
        };
        match self
            .persistence
            .set_valid_from_of_pending_wait_for_cow_orders(valid_from)
            .await
        {
            Ok(0) => {}
            Ok(orders) => {
                tracing::info!(
                    orders,
                    valid_from,
                    schedule,
                    "scheduled wait-for-CoW orders"
                );
                Metrics::get()
                    .wait_for_cow_orders_scheduled
                    .with_label_values(&[schedule])
                    .inc_by(orders);
            }
            Err(err) => tracing::warn!(?err, "failed to schedule wait-for-CoW orders"),
        }
    }

    /// Sleeps until the next auction is supposed to start, builds it and
    /// returns it.
    #[instrument(skip_all)]
    async fn next_auction(
        &self,
        start_block: BlockInfo,
        prev_auction: &mut Option<Arc<domain::Auction>>,
        prev_block: &mut Option<B256>,
    ) -> Option<Arc<domain::Auction>> {
        // wait for appropriate time to start building the auction
        let auction = self.cut_auction().await?;
        tracing::trace!(auction_id = ?auction.id, "auction cut");

        // Only run the solvers if the auction or block has changed.
        let previous_auction = prev_auction.replace(auction.clone());
        let previous_block = prev_block.replace(start_block.hash);
        if previous_auction.as_ref() == Some(&auction) && previous_block == Some(start_block.hash) {
            return None;
        }

        observe::log_auction_delta(previous_auction.as_deref(), &auction, &start_block);
        self.probes.liveness.auction();
        Metrics::auction_ready(start_block.observed_at);
        Some(auction)
    }

    async fn cut_auction(&self) -> Option<Arc<domain::Auction>> {
        let Some(auction) = self.solvable_orders_cache.current_auction().await else {
            tracing::debug!("no current auction");
            return None;
        };
        let id = self
            .persistence
            .get_next_auction_id()
            .await
            .inspect_err(|err| tracing::error!(?err, "failed to get next auction id"))
            .ok()?;
        Metrics::auction(id);

        // always update the auction because the tests use this as a readiness
        // probe
        self.persistence.archive_auction(id, &auction);

        if auction.orders.is_empty() {
            // Updating liveness probe to not report unhealthy due to this
            // optimization
            self.probes.liveness.auction();
            tracing::debug!("skipping empty auction");
            return None;
        }
        Some(Arc::new(domain::Auction {
            id,
            block: auction.block,
            orders: auction.orders,
            prices: auction.prices,
            surplus_capturing_jit_order_owners: auction.surplus_capturing_jit_order_owners,
        }))
    }

    #[instrument(skip_all)]
    async fn single_run(
        self: &Arc<Self>,
        auction: &Arc<domain::Auction>,
        start_block: BlockInfo,
        solve_deadline: DateTime<Utc>,
        leader: &LeaderLockTracker,
    ) {
        tracing::info!(auction_id = ?auction.id, deadline = %solve_deadline, "solving");

        // Mark all auction orders as `Ready` for competition
        self.persistence
            .store_order_events(auction.orders.iter().map(|o| o.uid), OrderEventLabel::Ready);
        tracing::trace!(auction_id = ?auction.id, "orders marked as ready");

        // Collect valid solutions from all drivers
        let solutions = self.fetch_solutions(auction, solve_deadline).await;
        observe::bids(&solutions);
        if solutions.is_empty() {
            return;
        }

        let ranking = self.winner_selection.arbitrate(solutions, auction);

        // Count and record the number of winners
        let num_winners = ranking.winners().count();
        if let Some(num_winners_f64) = num_winners.to_f64() {
            Metrics::get().auction_winners.observe(num_winners_f64);
        }

        let competition_simulation_block = self.eth.current_block().borrow().number;
        let block_deadline = competition_simulation_block + self.config.submission_deadline;

        // Solving takes seconds, long enough to lose the lock and for another
        // instance to take over, so only a current leader records the result.
        if !leader.is_leader() {
            tracing::warn!("lost the leader lock while solving, dropping the auction");
            return;
        }

        // Post-processing should not be executed asynchronously since it
        // includes steps of storing all the competition/auction-related
        // data to the DB.
        if let Err(err) = self
            .post_processing(auction, &ranking, block_deadline)
            .await
        {
            tracing::error!(?err, "failed to post-process competition");
            return;
        }
        tracing::trace!(auction_id = ?auction.id, "post-processing completed");

        // Mark all winning orders as `Executing`
        let winning_orders = ranking
            .winners()
            .flat_map(|b| b.solution().order_ids().copied())
            .collect::<HashSet<_>>();
        self.persistence
            .store_order_events(winning_orders.clone(), OrderEventLabel::Executing);

        // Mark the rest as `Considered` for execution
        self.persistence.store_order_events(
            ranking
                .non_winners()
                .flat_map(|b| b.solution().order_ids().copied())
                .filter(|order_id| !winning_orders.contains(order_id)),
            OrderEventLabel::Considered,
        );
        tracing::trace!(auction_id = ?auction.id, "orders marked as considered");
        Metrics::winner_declared(start_block, self.eth.current_block());

        if !leader.is_leader() {
            tracing::warn!("lost the leader lock, not settling");
            return;
        }
        for (solution_uid, winner) in ranking.enumerated().filter(|(_, bid)| bid.is_winner()) {
            let (driver, solution) = (winner.driver(), winner.solution());
            tracing::info!(driver = %driver.name, solution = %solution.id(), "winner");

            self.start_settlement_execution(
                auction,
                start_block,
                driver,
                solution,
                solution_uid,
                block_deadline,
            );
        }
        tracing::trace!(auction_id = ?auction.id, "settlement execution started");
        observe::unsettled(&ranking, auction);
    }

    /// Starts settlement execution in a background task. The function is async
    /// only to get access to the locks.
    fn start_settlement_execution(
        self: &Arc<Self>,
        auction: &domain::Auction,
        start_block: BlockInfo,
        driver: &Arc<infra::Driver>,
        solution: &Solution,
        solution_uid: usize,
        block_deadline: u64,
    ) {
        let auction_id = auction.id;
        // Checked against the calldata the driver reveals, in the settlement
        // task, before the authorization is signed.
        let buffer_manager = self
            .buffer_manager
            .clone()
            .map(|buffer_manager| (buffer_manager, solution.clone()));
        let solved_order_uids: HashSet<_> = solution.orders().keys().cloned().collect();
        let solution_id = solution.id();
        let solver = solution.solver();
        let self_ = self.clone();
        let driver_ = driver.clone();

        let settle_fut = async move {
            tracing::info!(driver = %driver_.name, solution = %solution_id, "settling");
            let submission_start = Instant::now();

            let buffer_manager_authorization = match buffer_manager {
                Some((buffer_manager, solution)) => {
                    let authorization = async {
                        let revealed = driver_
                            .reveal(reveal::Request {
                                solution_id,
                                auction_id,
                            })
                            .await?;
                        anyhow::Ok(
                            buffer_manager
                                .authorize(auction_id, &solution, block_deadline, &revealed.calldata)
                                .await?,
                        )
                    };
                    match authorization.await {
                        Ok(data) => Some(data),
                        Err(err) => {
                            tracing::error!(?err, driver = %driver_.name, "could not authorize the settlement through the buffer manager, not settling");
                            Metrics::single_run_completed(start_block.observed_at.elapsed());
                            return;
                        }
                    }
                }
                None => None,
            };

            let request = settle_call::Request::Auction(settle::Request {
                solution_id,
                submission_deadline_latest_block: block_deadline,
                auction_id,
                buffer_manager_authorization,
            });

            match self_
                .settle_coordinator
                .settle(&driver_, solver, solution_uid, request)
                .await
            {
                Ok(tx_hash) => {
                    Metrics::settle_ok(
                        &driver_,
                        solved_order_uids.len(),
                        submission_start.elapsed(),
                    );
                    tracing::debug!(?tx_hash, driver = %driver_.name, ?solver, "solution settled");
                }
                Err(err) => {
                    Metrics::settle_err(&driver_, submission_start.elapsed(), &err);
                    tracing::warn!(?err, driver = %driver_.name, "settlement failed");
                }
            }
            Metrics::single_run_completed(start_block.observed_at.elapsed());
        }
        .instrument(tracing::Span::current());

        tokio::spawn(settle_fut);
    }

    #[instrument(skip_all)]
    async fn post_processing(
        &self,
        auction: &domain::Auction,
        ranking: &Ranking,
        block_deadline: u64,
    ) -> Result<()> {
        let start = Instant::now();
        let reference_scores = ranking.reference_scores().clone();

        let order_lookup: std::collections::HashMap<_, _> = auction
            .orders
            .iter()
            .map(|order| (&order.uid, order))
            .collect();

        let fee_policies: Vec<_> = ranking
            .ranked()
            .flat_map(|bid| bid.solution().order_ids())
            .unique()
            .filter_map(|order_id| match order_lookup.get(order_id) {
                Some(auction_order) => {
                    Some((auction_order.uid, auction_order.protocol_fees.clone()))
                }
                None => {
                    tracing::debug!(?order_id, "order not found in auction");
                    None
                }
            })
            .collect();

        futures::try_join!(
            self.persistence
                .save_auction(auction, block_deadline)
                .map_err(|e| e.0.context("failed to save auction")),
            self.persistence
                .save_solutions(auction.id, ranking.all(), reference_scores)
                .map_err(|e| e.0.context("failed to save solutions")),
            self.persistence
                .store_fee_policies(auction.id, fee_policies)
                .map_err(|e| e.context("failed to fee_policies")),
        )
        .inspect_err(|err| tracing::warn!(?err, "failed to write post processed data to DB"))?;

        tracing::debug!(time = ?start.elapsed(), "post-processing done");

        Metrics::post_processed(start.elapsed());
        Ok(())
    }

    fn extensions(&self) -> impl Iterator<Item = &infra::SupportedExtensions> {
        self.drivers.iter().map(|driver| &driver.extensions)
    }

    /// Builds the auction requests, if no drivers have opted-in to
    /// delta-auctions or if a checkpoint is due, the second request will
    /// effectively be a copy of the first.
    async fn build_auction_requests(
        &self,
        auction: &Arc<domain::Auction>,
        deadline: DateTime<Utc>,
    ) -> (solve::EncodedRequests, solve::EncodedRequests) {
        let trusted_tokens = self.trusted_tokens.all();

        let (request, delta_request) = tokio::join!(
            async {
                let request = solve::Request::new(auction, &trusted_tokens, deadline).await;
                let compress = full_body_needs_compression(self.extensions());
                solve::EncodedRequests::new(request, compress)
            },
            async {
                self.build_delta_request(auction, &trusted_tokens, deadline)
                    .await
            },
        );
        Metrics::solve_request_body_sizes("full", &request);

        // On checkpoint auctions the delta drivers receive the full body.
        let delta_request = delta_request.unwrap_or_else(|| request.clone());
        Metrics::solve_request_body_sizes("delta", &delta_request);

        (request, delta_request)
    }

    /// Runs the solver competition, making all configured drivers participate.
    /// Returns all fair solutions sorted by their score (best to worst).
    #[instrument(skip_all)]
    async fn fetch_solutions(
        &self,
        auction: &Arc<domain::Auction>,
        deadline: DateTime<Utc>,
    ) -> Vec<competition::Bid<Unscored>> {
        let (request, delta_request) = self.build_auction_requests(auction, deadline).await;

        let mut bids = futures::future::join_all(self.drivers.iter().cloned().map(|driver| {
            let requests = if driver.extensions.auction_deltas {
                &delta_request
            } else {
                &request
            };
            async move {
                let solve_request = requests.for_driver(driver.extensions.compression).await;
                self.solve(driver, solve_request).await
            }
        }))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        let mut counter = HashMap::new();
        bids.retain(|bid| {
            let submission_address = bid.driver().submission_address;
            let is_solution_from_driver = bid.solution().solver() == submission_address;

            // Filter out solutions that don't come from their corresponding
            // submission address
            if !is_solution_from_driver {
                tracing::warn!(
                    driver = bid.driver().name,
                    ?submission_address,
                    "the solution received is not from the driver submission address"
                );
                return false;
            }

            // limit number of solutions per solver
            let driver = bid.driver().name.clone();
            let count = counter.entry(driver).or_insert(0);
            *count += 1;
            *count <= self.config.max_solutions_per_solver.get()
        });

        // Shuffle so that sorting randomly splits ties.
        bids.shuffle(&mut rand::rng());
        bids
    }

    /// Builds the delta request for this auction, shared by all drivers that
    /// opted into incremental auctions. Returns `None` when a full auction
    /// (checkpoint) is due instead.
    async fn build_delta_request(
        &self,
        auction: &Arc<domain::Auction>,
        trusted_tokens: &HashSet<Address>,
        deadline: chrono::DateTime<chrono::Utc>,
    ) -> Option<solve::EncodedRequests> {
        if !self
            .drivers
            .iter()
            .any(|driver| driver.extensions.auction_deltas)
        {
            return None;
        }
        let previous = self
            .delta_state
            .lock()
            .unwrap()
            .advance(Instant::now(), auction)?;
        let request = solve::Request::new_delta(&previous, auction, trusted_tokens, deadline).await;
        let compress = delta_body_needs_compression(self.extensions());
        Some(solve::EncodedRequests::new(request, compress))
    }

    /// Sends a `/solve` request to the driver and manages all error cases and
    /// records metrics and logs appropriately.
    #[instrument(skip_all, fields(driver = driver.name))]
    async fn solve(
        &self,
        driver: Arc<infra::Driver>,
        request: solve::Request,
    ) -> Vec<competition::Bid<Unscored>> {
        let start = Instant::now();
        let result = self.try_solve(Arc::clone(&driver), request).await;
        let solutions = match result {
            Ok(solutions) => {
                Metrics::solve_ok(&driver, start.elapsed());
                solutions
            }
            Err(err) => {
                Metrics::solve_err(&driver, start.elapsed(), &err);
                tracing::debug!(?err, driver = %driver.name, "solver didn't provide solutions");
                vec![]
            }
        };

        solutions
            .into_iter()
            .map(|solution| {
                Metrics::solution_ok(&driver);
                competition::Bid::new(solution, driver.clone())
            })
            .collect()
    }

    /// Sends `/solve` request to the driver and forwards errors to the caller.
    async fn try_solve(
        &self,
        driver: Arc<infra::Driver>,
        request: solve::Request,
    ) -> Result<Vec<competition::Solution>, SolveError> {
        let eth = self.eth.clone();
        let timeout = request.time_until_deadline();
        let driver_ = driver.clone();
        let fetch_response =
            async move { driver_.solve(request).await.map_err(SolveError::Failure) };
        let check_allowed = async move {
            let allowed = eth
                .contracts()
                .authenticator()
                .isSolver(driver.submission_address)
                .call()
                .await;
            match allowed {
                Ok(true) => Ok(()),
                Ok(false) => Err(SolveError::SolverDenyListed),
                Err(err) => {
                    tracing::error!(
                        ?err,
                        driver = %driver.name,
                        ?driver.submission_address,
                        "solver participation check failed"
                    );
                    Err(SolveError::SolverDenyListed)
                }
            }
        };
        // Whichever fails first drops the other, so a deny-listed solver can't
        // hold up the auction.
        let mut handle = tokio::task::spawn(
            futures::future::try_join(check_allowed, fetch_response).in_current_span(),
        );
        let ((), response) = tokio::time::timeout(timeout, &mut handle)
            .await
            .map_err(|_| {
                // Abort the background task to prevent memory leaks
                handle.abort();
                SolveError::Timeout
            })?
            .context("could not finish the task")
            .map_err(SolveError::Failure)??;

        if response.solutions.is_empty() {
            return Err(SolveError::NoSolutions);
        }
        Ok(response.into_domain())
    }
}

/// What the run loop should do with an auction given the current block timing.
#[derive(Debug, PartialEq)]
enum Schedule {
    /// Solve with this `/solve` deadline; solutions can land in the next
    /// block (or block timing is not synced at all).
    OnTime(DateTime<Utc>),
    /// Too late for the next block, but the maximum number of auctions were
    /// skipped since the last on-time auction: solve with a deadline
    /// targeting the block after the next one, never shorter than the minimum
    /// solve time.
    Forced(DateTime<Utc>),
    /// Too late for the next block: skip this auction.
    Skip {
        /// How much later the next block's deadline would have had to be to
        /// give solvers the minimum solve time.
        missed_by: Duration,
    },
}

/// Decides how to run an auction starting at `now`.
///
/// If the solve deadline is synced to the blockchain it is picked to end
/// shortly before the next block gets mined to maximize the chance that
/// solutions get mined instantly. Auctions that start too late to give solvers
/// `min_solve_time` before the next block get skipped instead of delayed,
/// unless `skips_since_on_time` already reached the configured maximum, in
/// which case they get forced.
///
/// This function panics if any of the time computations over- or
/// underflow. This should not happen as we deal with times within
/// seconds of the current time.
fn schedule_auction_impl(
    now: DateTime<Utc>,
    current_block: BlockInfo,
    min_solve_time: Duration,
    slot_config: Option<&SlotConfig>,
    skips_since_on_time: u32,
) -> Schedule {
    let minimum_deadline = now + min_solve_time;

    let Some(SlotConfig {
        slot_length,
        tx_propagation_latency,
        consecutive_skips_before_forcing,
    }) = slot_config
    else {
        return Schedule::OnTime(minimum_deadline);
    };

    let current_block_time =
        DateTime::from_timestamp_secs(current_block.timestamp.try_into().unwrap()).unwrap();
    let deadline = current_block_time + *slot_length - *tx_propagation_latency;

    if deadline >= minimum_deadline {
        return Schedule::OnTime(deadline);
    }
    if skips_since_on_time >= *consecutive_skips_before_forcing {
        return Schedule::Forced((deadline + *slot_length).max(minimum_deadline));
    }
    Schedule::Skip {
        missed_by: (minimum_deadline - deadline).to_std().unwrap_or_default(),
    }
}

#[derive(Debug, thiserror::Error)]
enum SolveError {
    #[error("the solver timed out")]
    Timeout,
    #[error("driver did not propose any solutions")]
    NoSolutions,
    #[error(transparent)]
    Failure(anyhow::Error),
    #[error("the solver got deny listed")]
    SolverDenyListed,
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "runloop")]
struct Metrics {
    /// Tracks the last executed auction.
    auction: prometheus::IntGauge,

    /// Tracks the number of auctions that were skipped because they started
    /// too late to give solvers the minimum solve time before the targeted
    /// block.
    skipped_auctions: prometheus::IntCounter,

    /// Tracks the number of auctions that started too late for the next block
    /// but were solved anyway (targeting the block after) because the
    /// maximum number of auctions had been skipped since the last on-time
    /// auction.
    forced_auctions: prometheus::IntCounter,

    /// Tracks the number of winners per auction.
    #[metric(buckets(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10))]
    auction_winners: prometheus::Histogram,

    /// Tracks the duration of successful driver `/solve` requests.
    #[metric(
        labels("driver", "result"),
        buckets(
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20
        )
    )]
    solve: prometheus::HistogramVec,

    /// Tracks driver solutions.
    #[metric(labels("driver", "result"))]
    solutions: prometheus::IntCounterVec,

    /// Tracks the result of driver `/reveal` requests.
    #[metric(labels("driver", "result"))]
    reveal: prometheus::HistogramVec,

    /// Tracks the times and results of driver `/settle` requests.
    #[metric(
        labels("driver", "result"),
        buckets(0, 3, 6, 9, 12, 15, 18, 21, 24, 27, 30, 33, 36, 39, 42, 45, 48)
    )]
    settle: prometheus::HistogramVec,

    /// Tracks the number of orders that were part of some but not the winning
    /// solutions.
    matched_unsettled: prometheus::IntCounter,

    /// Tracks the number of orders that were settled together with the
    /// settling driver.
    #[metric(labels("driver"))]
    settled: prometheus::IntCounterVec,

    /// Tracks the number of database errors.
    #[metric(labels("error_type"))]
    db_metric_error: prometheus::IntCounterVec,

    /// Tracks the time spent in post-processing after the auction has been
    /// solved and before sending a `settle` request.
    auction_postprocessing_time: prometheus::Histogram,

    /// Tracks the time spent running maintenance. This mostly consists of
    /// indexing new events.
    #[metric(buckets(0.01, 0.05, 0.1, 0.2, 0.5, 1, 1.5, 2, 2.5, 5))]
    service_maintenance_time: prometheus::Histogram,

    /// Total time between seeing the start block of the auction and declaring
    /// a winning driver.
    #[metric(buckets(
        0, 1, 2, 3, 4, 5, 6, 7, 7.25, 7.5, 7.75, 8, 8.25, 8.5, 8.75, 9, 9.25, 9.5, 9.75, 10, 10.25,
        10.5, 10.75, 11, 11.25, 11.5, 11.75, 12, 12.5, 13, 15, 17, 20
    ))]
    winner_declared: prometheus::Histogram,

    /// Total time spent in a single run of the run loop.
    #[metric(buckets(0, 3, 6, 9, 12, 15, 18, 21, 24, 27, 30, 33, 36, 39, 42, 45, 48))]
    single_run_time: prometheus::Histogram,

    /// Time difference between the current block and when the single run
    /// function is started.
    #[metric(buckets(
        0.25, 0.35, 0.40, 0.45, 0.5, 0.55, 0.6, 0.65, 0.7, 0.75, 1, 1.25, 1.5, 2
    ))]
    current_block_delay: prometheus::Histogram,

    /// Blocks between the auction's start block and the `/settle` call. Zero
    /// means the call still fits in the block the auction was built on; higher
    /// values count the block windows a single run burns.
    #[metric(buckets(0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64))]
    settle_blocks_elapsed: prometheus::Histogram,

    /// Seconds from the `/settle` call to the block the auction aimed at,
    /// negative once that block was already due. The `reference` label picks
    /// the clock: `block_timestamp` (nominal start) or `observed_at`.
    #[metric(
        labels("reference"),
        buckets(
            -4, -3, -2, -1.5, -1, -0.75, -0.5, -0.25, 0, 0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2,
            2.5, 3, 4, 6, 8, 12
        )
    )]
    settle_time_to_next_block: prometheus::HistogramVec,

    /// Tracks the size of the `/solve` request body in bytes. The `kind` label
    /// tells the two bodies apart: `full` is sent to regular drivers, `delta`
    /// to the drivers that opted into incremental auctions. Both are equal on
    /// checkpoint auctions and while no driver has opted in. The `encoding`
    /// label is `uncompressed` for the plain JSON and `br` for its brotli
    /// compressed copy, which only exists while some driver accepts
    /// compression.
    #[metric(
        labels("kind", "encoding"),
        buckets(
            1_000, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000, 1_000_000, 2_000_000,
            3_000_000, 4_000_000
        )
    )]
    solve_request_body_size: prometheus::HistogramVec,

    /// Tracks the wait-for-CoW orders that got their `valid_from`. The
    /// `schedule` label is `canonical_batch` when they wait for the next
    /// canonical batch, and `immediate` when canonical batches are off.
    #[metric(labels("schedule"))]
    wait_for_cow_orders_scheduled: prometheus::IntCounterVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Metrics::instance(metrics::get_storage_registry()).unwrap()
    }

    fn auction(auction_id: domain::auction::Id) {
        Self::get().auction.set(auction_id)
    }

    fn solve_ok(driver: &infra::Driver, elapsed: Duration) {
        Self::get()
            .solve
            .with_label_values(&[driver.name.as_str(), "success"])
            .observe(elapsed.as_secs_f64())
    }

    fn solve_err(driver: &infra::Driver, elapsed: Duration, err: &SolveError) {
        let label = match err {
            SolveError::Timeout => "timeout",
            SolveError::NoSolutions => "no_solutions",
            SolveError::Failure(_) => "error",
            SolveError::SolverDenyListed => "deny_listed",
        };
        Self::get()
            .solve
            .with_label_values(&[driver.name.as_str(), label])
            .observe(elapsed.as_secs_f64())
    }

    fn solution_ok(driver: &infra::Driver) {
        Self::get()
            .solutions
            .with_label_values(&[driver.name.as_str(), "success"])
            .inc();
    }

    fn settle_ok(driver: &infra::Driver, settled_order_count: usize, elapsed: Duration) {
        Self::get()
            .settle
            .with_label_values(&[driver.name.as_str(), "success"])
            .observe(elapsed.as_secs_f64());
        Self::get()
            .settled
            .with_label_values(&[&driver.name])
            .inc_by(settled_order_count.try_into().unwrap_or(u64::MAX));
    }

    fn settle_err(driver: &infra::Driver, elapsed: Duration, err: &SettleError) {
        let label = match err {
            SettleError::Other(_) => "error",
            SettleError::Timeout => "timeout",
        };
        Self::get()
            .settle
            .with_label_values(&[driver.name.as_str(), label])
            .observe(elapsed.as_secs_f64());
    }

    fn matched_unsettled(unsettled: HashSet<&domain::OrderUid>) {
        if !unsettled.is_empty() {
            tracing::debug!(?unsettled, "some orders were matched but not settled");
        }
        Self::get().matched_unsettled.inc_by(unsettled.len() as u64);
    }

    fn post_processed(elapsed: Duration) {
        Self::get()
            .auction_postprocessing_time
            .observe(elapsed.as_secs_f64());
    }

    fn single_run_completed(elapsed: Duration) {
        Self::get().single_run_time.observe(elapsed.as_secs_f64());
    }

    /// Records when the winner is declared, acts as a proxy to the time at
    /// which we call `/settle` on solvers. Additionally it records more
    /// metrics around `/settle` see [`Metrics::record_settle_block_metrics`]
    /// for details.
    fn winner_declared(start_block: BlockInfo, current_block: &CurrentBlockWatcher) {
        let elapsed = start_block.observed_at.elapsed();
        Self::get().winner_declared.observe(elapsed.as_secs_f64());

        Self::record_settle_block_metrics(start_block, current_block);
    }

    fn auction_ready(init_block_timestamp: Instant) {
        Self::get()
            .current_block_delay
            .observe(init_block_timestamp.elapsed().as_secs_f64())
    }

    /// Records where the `/settle` request lands relative to block production:
    /// block windows burned, plus the runway to the block the auction aimed at.
    /// Call immediately before the request goes out.
    fn record_settle_block_metrics(
        start_block: BlockInfo,
        current_block: &ethrpc::block_stream::CurrentBlockWatcher,
    ) {
        let head = current_block.borrow().number;
        Self::get()
            .settle_blocks_elapsed
            .observe(head.saturating_sub(start_block.number) as f64);

        Self::record_settle_time_to_next_block(start_block.number + 1, current_block.clone());
    }

    /// Runway to `target`, the block the auction aimed at; negative once it was
    /// already due. Recorded against both the block's self-reported timestamp
    /// and `observed_at`, which trails it by the block observation lag.
    fn record_settle_time_to_next_block(
        target: u64,
        watcher: ethrpc::block_stream::CurrentBlockWatcher,
    ) {
        if watcher.borrow().number > target {
            // The watcher holds only the head, so `target`'s clocks are gone.
            // These calls are `settle_blocks_elapsed` past its `le=1` bucket.
            return;
        }

        // Two clocks: `block.timestamp` is wall clock, `block.observed_at` is
        // monotonic, and neither is comparable to the other.
        let sent_at_monotonic = Instant::now();
        let sent_at = Utc::now().timestamp_millis() as f64 / 1e3;
        tokio::spawn(async move {
            let mut stream = ethrpc::block_stream::into_stream(watcher);
            while let Some(block) = stream.next().await {
                if block.number >= target {
                    let metric = &Self::get().settle_time_to_next_block;
                    metric
                        .with_label_values(&["block_timestamp"])
                        .observe(block.timestamp as f64 - sent_at);
                    metric
                        .with_label_values(&["observed_at"])
                        .observe(signed_secs_between(sent_at_monotonic, block.observed_at));
                    return;
                }
            }
        });
    }

    fn solve_request_body_sizes(kind: &'static str, requests: &solve::EncodedRequests) {
        let metric = &Self::get().solve_request_body_size;
        metric
            .with_label_values(&[kind, "uncompressed"])
            .observe(requests.body_size() as f64);
        // The compressed copy is built in the background, thus a task waits
        // for its size.
        let requests = requests.clone();
        tokio::spawn(async move {
            if let Some(size) = requests.compressed_body_size().await {
                metric.with_label_values(&[kind, "br"]).observe(size as f64);
            }
        });
    }
}

/// Whether the full `/solve` body needs a compressed copy. Delta drivers
/// receive the full body on checkpoint auctions, so any driver accepting
/// compression counts.
fn full_body_needs_compression<'a>(
    mut drivers: impl Iterator<Item = &'a infra::SupportedExtensions>,
) -> bool {
    drivers.any(|driver| driver.compression)
}

/// Whether the delta `/solve` body needs a compressed copy, i.e. some driver
/// receiving it accepts compression.
fn delta_body_needs_compression<'a>(
    mut drivers: impl Iterator<Item = &'a infra::SupportedExtensions>,
) -> bool {
    drivers.any(|driver| driver.auction_deltas && driver.compression)
}

/// Seconds from `from` to `to`, negative when `to` is the earlier instant.
fn signed_secs_between(from: Instant, to: Instant) -> f64 {
    match to.checked_duration_since(from) {
        Some(forward) => forward.as_secs_f64(),
        None => -from.duration_since(to).as_secs_f64(),
    }
}

pub mod observe {
    use {
        crate::domain::{
            self,
            competition::{Unscored, winner_selection::Ranking},
        },
        ethrpc::block_stream::BlockInfo,
        std::collections::HashSet,
    };

    pub fn log_auction_delta(
        previous: Option<&domain::Auction>,
        current: &domain::Auction,
        start_block: &BlockInfo,
    ) {
        let previous_uids = match previous {
            Some(previous) => previous
                .orders
                .iter()
                .map(|order| order.uid)
                .collect::<HashSet<_>>(),
            None => HashSet::new(),
        };
        let current_uids = current
            .orders
            .iter()
            .map(|order| order.uid)
            .collect::<HashSet<_>>();
        let added = current_uids.difference(&previous_uids);
        let removed = previous_uids.difference(&current_uids);
        tracing::debug!(
            id = current.id,
            added = ?added,
            "New orders in auction"
        );
        tracing::debug!(
            id = current.id,
            removed = ?removed,
            "Orders no longer in auction"
        );
        tracing::debug!(auction_id = current.id, ?start_block);
    }

    pub fn bids(bids: &[domain::competition::Bid<Unscored>]) {
        if bids.is_empty() {
            tracing::info!("no solutions for auction");
        }
        for bid in bids {
            tracing::debug!(
                driver = %bid.driver().name,
                orders = ?bid.solution().order_ids(),
                solution = %bid.solution().id(),
                "proposed solution"
            );
        }
    }

    /// Records metrics for the matched but unsettled orders.
    pub fn unsettled(ranking: &Ranking, auction: &domain::Auction) {
        let mut non_winning_orders = {
            let winning_orders = ranking
                .winners()
                .flat_map(|b| b.solution().order_ids())
                .collect::<HashSet<_>>();
            ranking
                .ranked()
                .flat_map(|b| b.solution().order_ids())
                .filter(|uid| !winning_orders.contains(uid))
                .collect::<HashSet<_>>()
        };
        // Report orders that were part of a non-winning solution candidate
        // but only if they were part of the auction (filter out jit orders)
        let auction_uids = auction.orders.iter().map(|o| o.uid).collect::<HashSet<_>>();
        non_winning_orders.retain(|uid| auction_uids.contains(uid));
        super::Metrics::matched_unsettled(non_winning_orders);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_with_timestamp(unix_timestamp: u64) -> BlockInfo {
        BlockInfo {
            timestamp: unix_timestamp,
            number: Default::default(),
            hash: Default::default(),
            parent_hash: Default::default(),
            gas_limit: Default::default(),
            gas_price: Default::default(),
            base_fee: Default::default(),
            observed_at: Instant::now(),
        }
    }

    fn extensions(auction_deltas: bool, compression: bool) -> infra::SupportedExtensions {
        infra::SupportedExtensions {
            auction_deltas,
            compression,
        }
    }

    #[test]
    fn no_compressed_copy_without_opted_in_drivers() {
        let drivers = [extensions(false, false), extensions(true, false)];
        assert!(!full_body_needs_compression(drivers.iter()));
        assert!(!delta_body_needs_compression(drivers.iter()));
    }

    #[test]
    fn only_full_body_compressed_for_full_auction_driver() {
        let drivers = [extensions(false, true), extensions(true, false)];
        assert!(full_body_needs_compression(drivers.iter()));
        assert!(!delta_body_needs_compression(drivers.iter()));
    }

    #[test]
    fn delta_compression_driver_needs_both_bodies_compressed() {
        // The delta driver receives the full body on checkpoint auctions.
        let drivers = [extensions(true, true), extensions(false, false)];
        assert!(full_body_needs_compression(drivers.iter()));
        assert!(delta_body_needs_compression(drivers.iter()));
    }

    #[test]
    fn signed_secs_between_handles_both_directions() {
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(1500);

        assert_eq!(signed_secs_between(earlier, later), 1.5);
        assert_eq!(signed_secs_between(later, earlier), -1.5);
        assert_eq!(signed_secs_between(earlier, earlier), 0.0);
    }

    #[test]
    fn solve_deadline_aligned_with_blockchain() {
        let min_solve_time = Duration::from_secs(9);

        type Ts = chrono::DateTime<chrono::Utc>;
        let last_block_timestamp = "2026-06-01T12:00:00Z".parse::<Ts>().unwrap().timestamp() as u64;
        let last_block = block_with_timestamp(last_block_timestamp);
        let now = "2026-06-01T12:00:01Z".parse::<Ts>().unwrap();

        // default deadline is `now + min_solve_time` (now + 9s)
        let standard_deadline = "2026-06-01T12:00:10Z".parse::<Ts>().unwrap();

        // syncing to blockchain is not configured -> deadline = now +
        // min_solve_time, even after skips (nothing gets skipped)
        let schedule = schedule_auction_impl(now, last_block, min_solve_time, None, 0);
        assert_eq!(schedule, Schedule::OnTime(standard_deadline));

        // both sync parameters provided -> deadline gets synced to expected
        // block production
        let slot_config = SlotConfig {
            slot_length: Duration::from_secs(12),
            tx_propagation_latency: Duration::from_secs(2),
            consecutive_skips_before_forcing: 2,
        };
        let schedule = |now, skips_since_on_time| {
            schedule_auction_impl(
                now,
                last_block,
                min_solve_time,
                Some(&slot_config),
                skips_since_on_time,
            )
        };

        // now is 1s after the last block (n), 11s left before the slot ends, 9s
        // before we are supposed to submit a solution, 9s minimum solve
        // time => synced deadline is equal to standard deadline (2s
        // before block n+1)
        assert_eq!(schedule(now, 0), Schedule::OnTime(standard_deadline));

        // now is 500ms after the last block (n), 9s minimum solve time ends
        // 500ms before the deadline for block n+1 => solvers get the extra time
        assert_eq!(
            schedule(now - Duration::from_millis(500), 0),
            Schedule::OnTime(standard_deadline)
        );

        // now is 2s after the last block (n), 10s left before the slot ends, 8s
        // before we are supposed to submit a solution for this slot, 9s
        // minimum solve time => we barely missed the deadline of the
        // current slot so the auction gets skipped while fewer than
        // `consecutive_skips_before_forcing` auctions were skipped since the
        // last on-time auction
        let late = now + Duration::from_secs(1);
        let skip = Schedule::Skip {
            missed_by: Duration::from_secs(1),
        };
        assert_eq!(schedule(late, 0), skip);
        assert_eq!(schedule(late, 1), skip);
        // ... and once the maximum is reached late auctions get forced to
        // target block n+2 instead (2s before block n+2)
        let forced = Schedule::Forced("2026-06-01T12:00:22Z".parse::<Ts>().unwrap());
        assert_eq!(schedule(late, 2), forced);
        assert_eq!(schedule(late, 3), forced);

        // now is 14s after the last block (n), block n+1 is overdue => the
        // forced deadline gives solvers at least the minimum solve time
        let very_late = now + Duration::from_secs(13);
        assert_eq!(
            schedule(very_late, 2),
            Schedule::Forced(very_late + min_solve_time)
        );

        // never skipping is allowed
        let never_skip = SlotConfig {
            consecutive_skips_before_forcing: 0,
            ..slot_config
        };
        assert_eq!(
            schedule_auction_impl(late, last_block, min_solve_time, Some(&never_skip), 0),
            forced
        );
    }

    #[test]
    fn delta_checkpoint_cadence() {
        let auction = |id| domain::Auction {
            id,
            block: 0,
            orders: vec![],
            prices: Default::default(),
            surplus_capturing_jit_order_owners: vec![],
        };
        let interval = Duration::from_secs(30);
        let mut state = DeltaState::new(interval);
        let start = Instant::now();

        // With a 30s interval the very first auction is sent in full (no
        // previous auction yet) and so is the first auction that starts 30s or
        // more after that checkpoint. Every delta is against the auction right
        // before it.
        let mut diffed_against = vec![];
        for (id, offset) in (0..).zip([0, 10, 20, 30, 40, 50, 60, 70]) {
            diffed_against.push(
                state
                    .advance(start + Duration::from_secs(offset), &Arc::new(auction(id)))
                    .map(|prev| prev.id),
            );
        }
        assert_eq!(
            diffed_against,
            [
                None,
                Some(0),
                Some(1),
                None,
                Some(3),
                Some(4),
                None,
                Some(6)
            ]
        );
    }
}
