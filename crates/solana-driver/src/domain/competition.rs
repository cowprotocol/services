//! One `Competition` per solver engine, mounted on the API under `/{name}`.

use {
    super::{
        Auction,
        Order,
        auction::Id,
        buy_token_accounts::{BuyTokenAccountCache, BuyTokenAccounts},
        execution_cost::{Charge, ExecutionCost},
        order_uid::OrderUid,
        priority_fee::{self, MAX_COMPUTE_UNIT_LIMIT, PriorityFeePolicy},
        program_error::ProgramError,
        protocol_fee,
        quote,
        settlement::{self, ResolveError, Tip, writable_accounts},
        slot::Slot,
        solution::{Solution, Trade},
    },
    crate::infra::{
        blockchain::{BundleSimulation, InvalidMintReason, Solana, TransactionSimulation},
        config::{Bundles, FeeHandler},
        solver::Solver,
    },
    base64::{Engine, prelude::BASE64_STANDARD},
    cow_solana_rpc::{RpcPrioritizationFee, UiTransactionError},
    itertools::Itertools,
    moka::sync::Cache,
    rand::seq::IndexedRandom,
    solana_sdk::{
        message::{VersionedMessage, v1},
        pubkey::Pubkey,
        signature::Signature,
        transaction::{TransactionError, VersionedTransaction},
    },
    std::{
        collections::HashMap,
        sync::Arc,
        time::{Duration, Instant},
    },
    strum::IntoEnumIterator,
    tracing::Instrument,
};

const SOLUTION_CACHE_TTL: Duration = Duration::from_secs(60);
/// The runtime's per-transaction account lock limit, counting static keys and
/// lookup-table loaded addresses. The SDK's `MAX_TX_ACCOUNT_LOCKS` (128)
/// applies only under the `increase_tx_account_lock_limit` feature, inactive
/// on mainnet.
const MAX_TRANSACTION_ACCOUNTS: usize = 64;
/// The most transactions one bundle can hold. Block engines take five, but a
/// relay in front of one adds its own payment transaction.
const MAX_BUNDLE_TRANSACTIONS: usize = 4;
/// The vote program, the owner of every vote account. Block engines drop a
/// bundle that locks a vote account, even read-only.
const VOTE_PROGRAM: Pubkey = solana_sdk::pubkey!("Vote111111111111111111111111111111111111111");
/// Reserved for the `/solve` response to reach the autopilot, which discards
/// a late one. The EVM driver's `http-time-buffer` default.
const HTTP_TIME_BUFFER: chrono::Duration = chrono::Duration::milliseconds(500);
/// The solver engine's share of the time left before the driver deadline;
/// the solution simulations get the rest. The EVM driver's
/// `solving-share-of-deadline` default.
const SOLVING_SHARE_OF_DEADLINE_PERCENT: i32 = 80;
/// Simulating a failed bundle leg alone to name its error stops this long
/// before the simulation deadline, so the deadline's timeout can't turn the
/// proven failure into no verdict.
const NAMING_MARGIN: Duration = Duration::from_millis(100);

/// Cache key for a proposed solution.
///
/// The engine assigns `solution_id` and may repeat ids across auctions, so
/// the key needs the autopilot-assigned `auction_id` too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    auction_id: Id,
    solution_id: u64,
}

/// All solutions from one `solve` call share the same auction, hence the
/// `Arc`.
#[derive(Clone)]
struct CachedSolution {
    auction: Arc<Auction>,
    solution: Solution,
}

pub(crate) struct Competition {
    solver: Solver,
    blockchain: Arc<Solana>,
    /// Shared with the driver's other solver engines, which solve the same
    /// auction.
    buy_token_accounts: BuyTokenAccountCache,
    priority_fee: PriorityFeePolicy,
    /// Bundle settings, `None` if bundles are off.
    bundles: Option<Bundles>,
    solutions: Cache<Key, CachedSolution>,
}

impl Competition {
    pub fn new(
        solver: Solver,
        blockchain: Arc<Solana>,
        buy_token_accounts: BuyTokenAccountCache,
        priority_fee: PriorityFeePolicy,
        bundles: Option<Bundles>,
    ) -> Self {
        init_outcomes(solver.name());
        Self {
            solver,
            blockchain,
            buy_token_accounts,
            priority_fee,
            bundles,
            solutions: Cache::builder().time_to_live(SOLUTION_CACHE_TTL).build(),
        }
    }

    pub fn solver_name(&self) -> &str {
        self.solver.name()
    }

    /// The tip for one settlement, paid to a tip account picked at random.
    /// `None` if bundles are off.
    fn tip(&self) -> Option<Tip> {
        let bundles = self.bundles.as_ref()?;
        Some(Tip {
            account: *bundles.tip_accounts.choose(&mut rand::rng())?,
            lamports: bundles.tip_lamports,
        })
    }

    fn count_solution(&self, outcome: &str) {
        metrics()
            .solve_solutions
            .with_label_values(&[outcome, self.solver.name()])
            .inc()
    }

    /// Solve the auction, drop the solutions whose settlement provably fails
    /// (over the byte limit or failing in simulation), cut the execution costs
    /// from the rest when the solver's fee handler is the driver, at the
    /// compute units their settlement declares and the fees their route's
    /// accounts recently paid, take every fill's protocol fees last, whoever
    /// the fee handler is, and cache them for a later `settle`. A solution
    /// whose route's fees could not be read keeps going, priced at the
    /// cluster-wide fees the limits were moved by.
    pub async fn solve(
        &self,
        auction_id: Id,
        mut auction: Auction,
    ) -> Result<Vec<Solution>, Error> {
        let now = chrono::Utc::now();
        let driver_deadline = auction.deadline - HTTP_TIME_BUFFER;
        auction.deadline = now + (driver_deadline - now) * SOLVING_SHARE_OF_DEADLINE_PERCENT / 100;
        let buy_token_accounts = auction
            .resolve_buy_token_accounts(auction_id, &self.blockchain, &self.buy_token_accounts)
            .await
            .map_err(Error::BuyTokenAccounts)?;
        auction
            .orders
            .retain(|order| !buy_token_accounts.unreceivable.contains(&order.uid));
        auction.split_sell_balances();
        auction.orders.retain(|order| {
            if order.available().has_zero_leg() {
                tracing::debug!(order = %order.uid, "dropping order, nothing fillable");
                return false;
            }
            true
        });
        if auction.orders.is_empty() {
            tracing::info!("no fillable order left; skipping solving");
            return Ok(Vec::new());
        }
        // Over no accounts, the RPC answers the cluster-wide fees.
        let reserve_fees = match self.solver.fee_handler() {
            FeeHandler::Driver => self
                .blockchain
                .recent_prioritization_fees(&[])
                .await
                .map_err(Error::Rpc)?,
            FeeHandler::Solver => Vec::new(),
        };
        let solutions = self
            .compute_solutions(&auction, Some(&buy_token_accounts), &reserve_fees)
            .await?;
        if solutions.is_empty() {
            return Ok(Vec::new());
        }
        auction.drop_landed_creations(&self.blockchain).await;
        // A timeout is no verdict.
        let window = driver_deadline
            .signed_duration_since(chrono::Utc::now())
            .to_std()
            .unwrap_or_default();
        let deadline = tokio::time::Instant::now() + window;
        let simulations = futures::future::join_all(solutions.iter().map(|solution| {
            let auction = &auction;
            async move {
                // The cut waits for the simulated units, and after the window
                // only the HTTP time buffer is left, so the fees pricing it are
                // fetched alongside the simulation and within the same window.
                let ((verdict, elapsed), fees) = tokio::join!(
                    async {
                        let started = Instant::now();
                        let verdict = tokio::time::timeout_at(
                            deadline,
                            self.simulate_solution(auction_id, auction, solution, deadline),
                        )
                        .await;
                        (verdict, started.elapsed())
                    },
                    async {
                        match self.solver.fee_handler() {
                            FeeHandler::Driver => Some(
                                tokio::time::timeout(window, self.prioritization_fees(solution))
                                    .await,
                            ),
                            FeeHandler::Solver => None,
                        }
                    },
                );
                let verdict = verdict.unwrap_or(Err(Error::SimulationTimedOut));
                (verdict, elapsed, fees)
            }
        }))
        .await;

        let auction = Arc::new(auction);
        let costs = ExecutionCost {
            rent: &buy_token_accounts.missing,
            native_prices: &auction.native_prices,
        };
        let orders = orders_by_uid(&auction.orders);
        let window_ms = window.as_millis() as u64;
        let mut kept = Vec::new();
        for (mut solution, (verdict, elapsed, fees)) in solutions.into_iter().zip(simulations) {
            metrics()
                .solve_simulations
                .with_label_values(&[
                    verdict.as_ref().err().map_or("passed", error_label),
                    self.solver.name(),
                ])
                .inc();
            let elapsed_ms = elapsed.as_millis() as u64;
            let order_uids = solution
                .trades
                .iter()
                .map(|trade| trade.order_uid.to_string())
                .collect::<Vec<_>>();
            match &verdict {
                // Compared with the slot of a later failing `/settle`
                // simulation, this separates a lagging bundle endpoint from
                // state that changed in between.
                Ok((slot, units_consumed)) => tracing::info!(
                    solver = %self.solver.name(),
                    solution_id = solution.id,
                    slot = %slot,
                    ?units_consumed,
                    orders = ?order_uids,
                    elapsed_ms,
                    window_ms,
                    "solution simulation passed"
                ),
                Err(error) if proves_failure(error) => {
                    tracing::warn!(
                        solver = %self.solver.name(),
                        solution_id = solution.id,
                        ?error,
                        orders = ?order_uids,
                        elapsed_ms,
                        window_ms,
                        "dropping solution, its settlement fails in simulation"
                    );
                    self.count_solution(error_label(error));
                    continue;
                }
                Err(error) => tracing::info!(
                    solver = %self.solver.name(),
                    solution_id = solution.id,
                    ?error,
                    orders = ?order_uids,
                    elapsed_ms,
                    window_ms,
                    "solution simulation inconclusive"
                ),
            }
            if let Ok((_, Some(units))) = verdict {
                // The trader pays for the declared limit, so an engine's
                // estimate over the usage would only pad their fee, and one
                // under it would fail the settlement.
                solution.cu_estimate = Some(self.priority_fee.compute_unit_limit(units));
            }
            if let Some(fees) = fees {
                let outcome = match &fees {
                    Ok(Ok(_)) => "read",
                    Ok(Err(error)) => error_label(error),
                    Err(_) => "timed_out",
                };
                metrics()
                    .solve_fee_reads
                    .with_label_values(&[outcome, self.solver.name()])
                    .inc();
                // A failed or late fetch is no verdict on the solution: its
                // cut falls back to the reserve's cluster-wide fees, which
                // floor what the route's accounts pay, so the trader keeps
                // the difference. A route whose own accounts price it over
                // the budget passes here and is refused at `settle`.
                let fees: &[RpcPrioritizationFee] = match &fees {
                    Ok(Ok(fees)) => fees,
                    Ok(Err(error)) => {
                        tracing::warn!(
                            solver = %self.solver.name(),
                            solution_id = solution.id,
                            orders = ?order_uids,
                            ?error,
                            "solution's prioritization fees failed, pricing its cut at the reserve's"
                        );
                        &reserve_fees
                    }
                    Err(_) => {
                        tracing::warn!(
                            solver = %self.solver.name(),
                            solution_id = solution.id,
                            orders = ?order_uids,
                            window_ms,
                            "solution's prioritization fees timed out, pricing its cut at the reserve's"
                        );
                        &reserve_fees
                    }
                };
                // The cut and its budget check price this limit, so `settle`
                // declares it instead of the runtime's default, which can be
                // several times larger.
                solution
                    .cu_estimate
                    .get_or_insert(self.priority_fee.default_compute_unit_limit);
                let network_fee = match self.network_fee_at(fees, &solution) {
                    Ok(network_fee) => network_fee,
                    Err(reason) => {
                        tracing::warn!(
                            solver = %self.solver.name(),
                            solution_id = solution.id,
                            orders = ?order_uids,
                            %reason,
                            "dropping solution, its network fee is over budget"
                        );
                        self.count_solution("priority_fee_too_high");
                        continue;
                    }
                };
                if let Err(reason) = costs.apply(&mut solution, &orders, network_fee) {
                    tracing::warn!(
                        solver = %self.solver.name(),
                        solution_id = solution.id,
                        orders = ?order_uids,
                        %reason,
                        "dropping solution the execution costs cannot be cut from"
                    );
                    self.count_solution("cut_rejected");
                    continue;
                }
            }
            if let Err(reason) = protocol_fee::apply(&auction.fee_policies, &mut solution, &orders)
            {
                tracing::warn!(
                    solver = %self.solver.name(),
                    solution_id = solution.id,
                    orders = ?order_uids,
                    %reason,
                    "dropping solution the protocol fees cannot be taken from"
                );
                self.count_solution("protocol_fee_rejected");
                continue;
            }
            self.solutions.insert(
                Key {
                    auction_id,
                    solution_id: solution.id,
                },
                CachedSolution {
                    auction: Arc::clone(&auction),
                    solution: solution.clone(),
                },
            );
            self.count_solution("kept");
            kept.push(solution);
        }
        Ok(kept)
    }

    /// Check the solution's settlement fits the network's byte and account
    /// lock limits, then simulate it as one atomic bundle behind the
    /// creations of its orders not created on chain yet. Any failure would
    /// win the auction and then fail to settle. An error that
    /// [`proves_failure`] is a verdict on the solution; any other means the
    /// driver could not find out. A pass returns the slot the bundle
    /// simulated against and the compute units the settlement consumed,
    /// simulated at the ceiling whatever limit it will declare.
    async fn simulate_solution(
        &self,
        auction_id: Id,
        auction: &Auction,
        solution: &Solution,
        deadline: tokio::time::Instant,
    ) -> Result<(Slot, Option<u64>), Error> {
        let program_id = self.blockchain.program_id();
        let orders = orders_with_trades(auction.orders.clone(), solution);
        let order_uids = orders
            .iter()
            .map(|order| order.uid.to_string())
            .collect::<Vec<_>>();
        let (creation_uids, mut bundle): (Vec<_>, Vec<_>) = orders
            .iter()
            .filter_map(|order| Some((order.uid, auction.creations.get(&order.uid).cloned()?)))
            .unzip();
        // The limit only caps the simulation, so the ceiling measures the
        // usage of every route, including one its engine underestimated.
        let settlement = super::Settlement::new(
            program_id,
            Some(auction_id),
            orders,
            Solution {
                cu_estimate: Some(MAX_COMPUTE_UNIT_LIMIT),
                ..solution.clone()
            },
        )?;
        let resolved = settlement
            .resolve_accounts(&self.blockchain, self.solver.pubkey())
            .await?
            .with_max_native_shortfall(self.solver.max_native_shortfall())
            .with_tip(self.tip());
        // The simulation skips signature checks and replaces every blockhash,
        // so an unsigned transaction saves the signing and the fetch.
        bundle.push(resolved.unsigned()?);
        bundle.iter().try_for_each(check_size)?;
        if let Some(accounts) = bundle
            .iter()
            .map(account_count)
            .find(|accounts| *accounts > MAX_TRANSACTION_ACCOUNTS)
        {
            return Err(Error::TooManyAccounts { accounts });
        }
        tracing::debug!(
            solution_id = solution.id,
            orders = ?order_uids,
            creations = ?creation_uids.iter().map(ToString::to_string).collect::<Vec<_>>(),
            bytes = bundle.iter().filter_map(encoded_size).sum::<u64>(),
            "simulating settlement bundle"
        );

        let BundleSimulation { slot, results } = self
            .blockchain
            .simulate_bundle(&bundle)
            .await
            .map_err(Error::Rpc)?;
        for (leg, (transaction, result)) in bundle.iter().zip(&results).enumerate() {
            if let Some(err) = &result.err {
                // Named here because the bundle endpoint may return no logs
                // for a failed leg. `solve` warns about the dropped solution.
                tracing::debug!(
                    solver = %self.solver.name(),
                    solution_id = solution.id,
                    orders = ?order_uids,
                    leg,
                    creation = ?creation_uids.get(leg).map(ToString::to_string),
                    program = ?failing_program(transaction, &err.clone().into()).map(|program| program.to_string()),
                    logs = ?result.logs,
                    slot = %slot,
                    "bundle simulation failed"
                );
                let mut program_error = result
                    .logs
                    .as_deref()
                    .and_then(|logs| ProgramError::from_logs(program_id, logs));
                if program_error.is_none() {
                    program_error = tokio::time::timeout_at(
                        deadline - NAMING_MARGIN,
                        program_error_alone(&self.blockchain, transaction, err),
                    )
                    .await
                    .ok()
                    .flatten();
                }
                return Err(Error::SimulationFailed {
                    program_error,
                    err: err.clone(),
                });
            }
        }
        if results.len() < bundle.len() {
            return Err(Error::IncompleteSimulation {
                executed: results.len(),
                legs: bundle.len(),
            });
        }
        Ok((
            slot,
            results.last().and_then(|result| result.units_consumed),
        ))
    }

    /// Send the auction to the solver engine and return its deduplicated
    /// solutions without caching them. When the solver's fee handler is the
    /// driver, the limits sent to the engine are moved by the execution cost
    /// at the policy's default compute units over `reserve_fees`, the
    /// cluster-wide fees, and every fill is tightened by the solver fee; the
    /// execution costs themselves are not cut here.
    ///
    /// `buy_token_accounts` is the auction's resolution, `None` for a quote:
    /// its execution costs are reported, not cut, and nothing is flagged.
    pub async fn compute_solutions(
        &self,
        auction: &Auction,
        buy_token_accounts: Option<&BuyTokenAccounts>,
        reserve_fees: &[RpcPrioritizationFee],
    ) -> Result<Vec<Solution>, Error> {
        let no_rent = HashMap::new();
        let charge = match self.solver.fee_handler() {
            FeeHandler::Solver => Charge::Engine {
                missing_buy_token_accounts: buy_token_accounts
                    .map(|accounts| accounts.missing.keys().copied().collect())
                    .unwrap_or_default(),
            },
            FeeHandler::Driver => {
                let costs = ExecutionCost {
                    rent: buy_token_accounts.map_or(&no_rent, |accounts| &accounts.missing),
                    native_prices: &auction.native_prices,
                };
                let network_fee =
                    buy_token_accounts.map_or(0, |_| self.network_fee_reserve(reserve_fees));
                Charge::Driver {
                    cuts: costs.cuts(&auction.orders, network_fee),
                    fee: self.solver.solver_fee(),
                }
            }
        };
        let solutions = self
            .solver
            .solve(
                auction,
                self.blockchain.program_id(),
                &charge,
                buy_token_accounts.map(|accounts| &accounts.buffer_balances),
            )
            .await?;

        // Discard solutions with duplicate ids. The first occurrence wins, and
        // `unique_by` keeps response order. The engine may repeat ids across
        // requests, so this check covers the current response and not the
        // cache.
        let total = solutions.len();
        let solutions: Vec<Solution> = solutions.into_iter().unique_by(|s| s.id).collect();
        if solutions.len() < total {
            tracing::warn!(
                solver = %self.solver.name(),
                discarded = total - solutions.len(),
                "discarding solutions with duplicate ids"
            );
        }

        let Charge::Driver { fee: Some(fee), .. } = &charge else {
            return Ok(solutions);
        };
        let orders = orders_by_uid(&auction.orders);
        let mut tightened = Vec::with_capacity(solutions.len());
        for mut solution in solutions {
            let order_uids = solution
                .trades
                .iter()
                .map(|trade| trade.order_uid.to_string())
                .collect::<Vec<_>>();
            if let Err(reason) = fee.apply(&mut solution, &orders) {
                tracing::warn!(
                    solver = %self.solver.name(),
                    solution_id = solution.id,
                    orders = ?order_uids,
                    %reason,
                    "dropping solution the solver fee cannot be applied to"
                );
                // A quote's drop has no solve-time count to add up to.
                if buy_token_accounts.is_some() {
                    self.count_solution("fee_rejected");
                }
                continue;
            }
            tightened.push(solution);
        }
        Ok(tightened)
    }

    /// The network fee the limit legs sent to the engine are moved by, before
    /// any route is known: the signature fee plus the priority fee at the
    /// policy's default compute unit limit over the fees lately paid
    /// cluster-wide, or the budget when that is over it, plus the bundle
    /// tip. Cluster-wide fees floor what any route's accounts pay, so a fill
    /// priced at the same units, see [`Self::network_fee_at`], pays at least
    /// this much, and a fill on the moved limit whose route pays more is
    /// dropped. The fees also price the cut of a solution whose own fee read
    /// failed: such a fill is kept when its route pays more, and only
    /// `settle` checks the route against the budget.
    fn network_fee_reserve(&self, fees: &[RpcPrioritizationFee]) -> u64 {
        self.priority_fee
            .estimate(fees, None)
            .map_or_else(
                |_| self.priority_fee.max_network_fee(),
                |estimate| estimate.network_fee(),
            )
            .saturating_add(self.tip_lamports())
    }

    /// The tip per settlement in lamports, 0 if bundles are off.
    fn tip_lamports(&self) -> u64 {
        self.bundles
            .as_ref()
            .map_or(0, |bundles| bundles.tip_lamports)
    }

    /// The network fee of settling `solution`, in lamports: the signature fee
    /// plus the priority fee over the accounts its interactions write, at its
    /// compute unit estimate, or else the policy's default, plus the bundle
    /// tip. The tip doesn't count against the priority fee budget.
    pub async fn network_fee(&self, solution: &Solution) -> Result<u64, Error> {
        let fees = self.prioritization_fees(solution).await?;
        Ok(self.network_fee_at(&fees, solution)?)
    }

    /// The fees recently paid over the accounts `solution`'s interactions
    /// write. A quote's settlement accounts are placeholders, so only the
    /// interactions' accounts are read.
    async fn prioritization_fees(
        &self,
        solution: &Solution,
    ) -> Result<Vec<RpcPrioritizationFee>, Error> {
        // `settle` also reads the order PDA and the user's token accounts;
        // those are cold, so the price is the same.
        let writable = writable_accounts(self.solver.pubkey(), &solution.interactions);
        self.blockchain
            .recent_prioritization_fees(&writable)
            .await
            .map_err(Error::Rpc)
    }

    /// [`Self::network_fee`] over fees already fetched.
    fn network_fee_at(
        &self,
        fees: &[RpcPrioritizationFee],
        solution: &Solution,
    ) -> Result<u64, priority_fee::OverBudget> {
        let estimate = self.priority_fee.estimate(fees, solution.cu_estimate)?;
        let network_fee = estimate.network_fee().saturating_add(self.tip_lamports());
        tracing::debug!(
            solution_id = solution.id,
            compute_unit_price = estimate.compute_unit_price,
            network_fee,
            "network fee estimated"
        );
        Ok(network_fee)
    }

    /// The unsigned settlement of `solution`, filling `owner`'s order of the
    /// executed amounts in place of the placeholder `quoted`.
    pub async fn quote_settlement(
        &self,
        quoted: &Order,
        solution: &Solution,
        trade: &Trade,
        owner: Pubkey,
    ) -> Result<VersionedTransaction, Error> {
        let program_id = self.blockchain.program_id();
        let buy_mint = (!quoted.buys_native_sol()).then_some(quoted.buy_token);
        let programs = self
            .blockchain
            .token_programs([quoted.sell_token].into_iter().chain(buy_mint))
            .await
            .map_err(Error::Rpc)?;
        let program = |mint: Pubkey| {
            programs
                .get(&mint)
                .copied()
                .unwrap_or(Err(InvalidMintReason::AccountNotFound))
                .map_err(|reason| ResolveError::InvalidMint { mint, reason })
        };
        let sell_program = program(quoted.sell_token)?;
        let buy_program = buy_mint.map(program).transpose()?;
        let order = quote::order(&program_id, quoted, trade, owner, sell_program, buy_program)?;
        // The engine filled the placeholder order, the settlement fills the
        // quote's.
        let mut filled = solution.clone();
        for trade in &mut filled.trades {
            trade.order_uid = order.uid;
        }
        // A quote's settlement is only simulated, so it declares the ceiling
        // and a route its engine underestimated still finishes.
        filled.cu_estimate = Some(MAX_COMPUTE_UNIT_LIMIT);
        let settlement = super::Settlement::new(program_id, None, vec![order], filled)?;
        let resolved = settlement
            .resolve_accounts(&self.blockchain, self.solver.pubkey())
            .await?
            .with_max_native_shortfall(self.solver.max_native_shortfall())
            .with_tip(self.tip());
        Ok(resolved.unsigned()?)
    }

    /// Submit a previously proposed solution on chain.
    ///
    /// The work runs on a spawned task: a client disconnect must not cancel
    /// a settlement mid-flight, and a dropped join handle detaches the task
    /// to run to completion. An abort between consuming the solution and the
    /// send would destroy the solution without submitting; an abort mid-send
    /// would lose the returned signature. The task terminates on its own:
    /// each RPC request has the client's timeout, and every wait ends once
    /// the node reaches the submission deadline slot. The settlement's
    /// blockhash expires around that slot, after which the transaction
    /// cannot land.
    ///
    /// A successful return means the transaction reached the cluster at the
    /// RPC client's configured commitment level. This makes the Solana
    /// driver's 200 semantics match the EVM driver's: the response is only
    /// returned after the transaction is confirmed on-chain. The response is
    /// informational; the indexer remains the authority on settlement state.
    pub async fn settle(
        self: &Arc<Self>,
        auction_id: Id,
        solution_id: u64,
        submission_deadline_slot: u64,
        creations: Vec<VersionedTransaction>,
    ) -> Result<Signature, Error> {
        let this = Arc::clone(self);
        let task = tokio::spawn(
            async move {
                let result = this
                    .process_settle_request(
                        auction_id,
                        solution_id,
                        submission_deadline_slot,
                        creations,
                    )
                    .await;
                match &result {
                    Ok(signature) => tracing::info!(%signature, "settlement submitted"),
                    Err(error) => tracing::warn!(?error, "settle failed"),
                }
                metrics()
                    .outcomes
                    .with_label_values(&[outcome_label(&result), this.solver.name()])
                    .inc();
                result
            }
            .instrument(tracing::info_span!("settle", ?auction_id, solution_id)),
        );
        task.await.unwrap_or_else(|error| {
            tracing::error!(?error, "settle task panicked");
            // The task's own counting unwound with the panic, so the panic
            // is counted here. Every other outcome counts inside the task,
            // which keeps counting when a disconnect detaches it.
            let result = Err(Error::TaskPanicked);
            metrics()
                .outcomes
                .with_label_values(&[outcome_label(&result), self.solver.name()])
                .inc();
            result
        })
    }

    /// The settlement worker spawned by [`settle`](Self::settle).
    ///
    /// A send failure does not restore the solution: the transaction may
    /// have reached the network despite the error, and a retry could settle
    /// twice.
    ///
    /// Deferred work:
    /// - admission semaphore(1),
    /// - pre-submission simulation.
    async fn process_settle_request(
        self: &Arc<Self>,
        auction_id: Id,
        solution_id: u64,
        submission_deadline_slot: u64,
        creations: Vec<VersionedTransaction>,
    ) -> Result<Signature, Error> {
        let key = Key {
            auction_id,
            solution_id,
        };
        let CachedSolution { auction, solution } = self
            .solutions
            .get(&key)
            .ok_or(Error::SolutionNotAvailable)?;

        let current_slot = self.blockchain.slot().await.map_err(Error::Rpc)?;
        if current_slot >= submission_deadline_slot {
            return Err(Error::DeadlineExceeded);
        }

        // TODO: admission semaphore(1).

        let program_id = self.blockchain.program_id();

        let orders = orders_with_trades(auction.orders.clone(), &solution);
        tracing::debug!(
            orders = ?orders.iter().map(|order| order.uid.to_string()).collect::<Vec<_>>(),
            "settling orders"
        );

        let settlement = super::Settlement::new(program_id, Some(auction_id), orders, solution)?;

        // Land the creations only after the solution validated: an invalid
        // solution must not cost the funder any fees. They get the full
        // remaining window: the settlement cannot run without them, so
        // reserving time for it would only waste attempts. If they use it up,
        // the settle fails with `DeadlineExceeded` before the settlement is
        // sent. With bundles on, they wait instead and go out in one bundle
        // with the settlement, if they fit.
        let creations = self
            .bundled_creations(creations, submission_deadline_slot)
            .await?;

        let resolved = settlement
            .resolve_accounts(&self.blockchain, self.solver.pubkey())
            .await?
            .with_max_native_shortfall(self.solver.max_native_shortfall())
            .with_tip(self.tip());

        let compute_unit_limit = resolved.compute_unit_limit()?;
        let (estimate, blockhash, locks_vote_account) = tokio::try_join!(
            self.estimate_priority_fee(&resolved, compute_unit_limit),
            async {
                self.blockchain
                    .blockhash_expiring_at(submission_deadline_slot)
                    .await
                    .map_err(Error::Rpc)
            },
            async {
                Ok(match &self.bundles {
                    Some(_) => self.locks_vote_account(&resolved.unsigned()?).await,
                    None => false,
                })
            },
        )?;
        // A bundle that locks a vote account would never land, so such a
        // settlement goes out alone: its creations land first, through the
        // RPC endpoint, as with bundles off.
        let creations = if locks_vote_account {
            tracing::info!("settlement locks a vote account, sending it without a bundle");
            self.land_creations(&creations, submission_deadline_slot)
                .await?;
            Vec::new()
        } else {
            creations
        };
        let transaction = resolved
            .encode(self.solver.signer(), blockhash, estimate)
            .await?;
        observe_transaction(&transaction, compute_unit_limit);
        check_size(&transaction)?;

        self.simulate_settlement(&creations, &transaction).await?;

        // `until_slot` starts the send even past the deadline, so a passed
        // deadline is caught here, before the solution is consumed and while
        // a retry is still possible.
        let slot = self.blockchain.slot().await.map_err(Error::Rpc)?;
        if slot >= submission_deadline_slot {
            return Err(Error::DeadlineExceeded);
        }

        // Consume the entry only now, when the transaction is about to reach
        // the network. One atomic removal takes the chosen solution. A
        // concurrent `/settle` for it then observes a missing entry and
        // cannot settle the solution again. The auction's other solutions
        // stay in the cache because the autopilot can award several winners
        // per auction. Those winners have disjoint token pairs, so they
        // cannot share an order.
        if self.solutions.remove(&key).is_none() {
            return Err(Error::SolutionNotAvailable);
        }

        // The driver signs the transaction, so the signature is known before
        // the send. A confirmation that never returns must still leave it in
        // the logs.
        if let Some(signature) = transaction.signatures.first() {
            tracing::info!(%signature, version = ?transaction.version(), "submitting settlement");
        }

        let signature = match &self.bundles {
            Some(bundles) => {
                let landing_slot = slot
                    .saturating_add(bundles.landing_slots)
                    .min(submission_deadline_slot);
                if locks_vote_account {
                    // Block engines would drop the bundle, but a plain
                    // `sendTransaction` to the same endpoints goes out over
                    // TPU, where a vote account doesn't matter. The settlement
                    // keeps the tip the endpoints require.
                    self.submit_without_bundle(&transaction, landing_slot, submission_deadline_slot)
                        .await?
                } else {
                    self.submit_bundle(
                        &creations,
                        &transaction,
                        landing_slot,
                        submission_deadline_slot,
                    )
                    .await?
                }
            }
            None => self.submit(&transaction, submission_deadline_slot).await?,
        };

        Ok(signature)
    }

    /// Send the settlement through the RPC endpoint and wait for it to land,
    /// until the node reaches `deadline_slot`.
    async fn submit(
        &self,
        transaction: &VersionedTransaction,
        deadline_slot: u64,
    ) -> Result<Signature, Error> {
        // TODO: a provably unsent transaction (connect failure at send time)
        // loses the solution here; restore the cache entry on that class. Needs
        // the send/confirm split in cow-solana-rpc (planned follow-up PR).
        self.blockchain
            .until_slot(
                deadline_slot,
                self.blockchain.send_and_confirm_transaction(transaction),
            )
            .await
            .ok_or_else(|| {
                if let Some(signature) = transaction.signatures.first() {
                    tracing::warn!(
                        %signature,
                        "confirmation timed out, the transaction may still land"
                    );
                }
                Error::DeadlineExceeded
            })?
            .map_err(submission_error)
    }

    /// Send `creations` and then the settlement as one bundle and wait for it
    /// to land, until the node reaches `landing_slot`. If no endpoint accepts
    /// the bundle, or it hasn't landed by then, send the same transactions
    /// through the RPC endpoint until `deadline_slot`: the creations first,
    /// then the settlement. Both paths send the same signed transactions, so
    /// each lands at most once, and the settlement pays the tip either way.
    /// Through the RPC endpoint, unlike in a bundle, a creation can land even
    /// if the settlement then fails.
    async fn submit_bundle(
        &self,
        creations: &[VersionedTransaction],
        settlement: &VersionedTransaction,
        landing_slot: u64,
        deadline_slot: u64,
    ) -> Result<Signature, Error> {
        let count = |outcome: &str| {
            metrics()
                .bundles
                .with_label_values(&[outcome, self.solver.name()])
                .inc()
        };
        let bundle = [creations, std::slice::from_ref(settlement)].concat();
        let sent = self
            .blockchain
            .until_slot(
                landing_slot,
                self.blockchain.send_and_confirm_bundle(&bundle),
            )
            .await;
        match sent.map(|sent| sent.map_err(submission_error)) {
            Some(Ok(signature)) => {
                count("landed");
                Ok(signature)
            }
            Some(Err(reverted @ Error::Reverted { .. })) => {
                count("reverted");
                Err(reverted)
            }
            Some(Err(error)) => {
                count("failed");
                tracing::warn!(?error, "bundle failed, falling back to the RPC endpoint");
                self.submit_after_bundle(creations, settlement, deadline_slot)
                    .await
            }
            // The landing window ends at the deadline, so the RPC endpoint gets
            // no time. Skip the fallback, since `submit` would still send the
            // settlement once (see `until_slot`).
            None if landing_slot >= deadline_slot => {
                count("not_landed");
                tracing::warn!("bundle did not land by the deadline, it may still land");
                Err(Error::DeadlineExceeded)
            }
            None => {
                count("not_landed");
                tracing::warn!(
                    landing_slot,
                    "bundle did not land in time, falling back to the RPC endpoint"
                );
                self.submit_after_bundle(creations, settlement, deadline_slot)
                    .await
            }
        }
    }

    /// Send the creations and then the settlement through the RPC endpoint
    /// after their bundle failed or didn't land in time. The bundle can still
    /// land during these sends. The node then rejects the settlement as
    /// already processed, so a rejected send takes the settlement's on-chain
    /// status if it has one.
    async fn submit_after_bundle(
        &self,
        creations: &[VersionedTransaction],
        settlement: &VersionedTransaction,
        deadline_slot: u64,
    ) -> Result<Signature, Error> {
        // The bundle may already have sent the settlement, so a failed creation
        // doesn't prove it unsent. Report `FailedToSubmit`, not
        // `FailedToCreate`.
        self.land_creations(creations, deadline_slot)
            .await
            .map_err(|error| match error {
                Error::FailedToCreate(err) => Error::FailedToSubmit { err },
                error => error,
            })?;
        let sent = self.submit(settlement, deadline_slot).await;
        // `signature_status` is an RPC call. It sits last in the chain so that
        // it only runs when the node rejected the send.
        if let Err(Error::FailedToSubmit { .. }) = &sent
            && let Some(signature) = settlement.signatures.first()
            && let Ok(Some(outcome)) = self.blockchain.signature_status(signature).await
        {
            return outcome
                .map(|()| *signature)
                .map_err(|err| Error::Reverted { err });
        }
        sent
    }

    /// Send the settlement to the bundle endpoints through `sendTransaction`
    /// and wait for it to land, until the node reaches `landing_slot`. If no
    /// endpoint takes it, or it hasn't landed by then, send it through the RPC
    /// endpoint until `deadline_slot`. An endpoint can still land it during
    /// that send, which [`Self::submit_after_bundle`] accounts for.
    async fn submit_without_bundle(
        &self,
        settlement: &VersionedTransaction,
        landing_slot: u64,
        deadline_slot: u64,
    ) -> Result<Signature, Error> {
        let count = |outcome: &str| {
            metrics()
                .vote_account_sends
                .with_label_values(&[outcome, self.solver.name()])
                .inc()
        };
        let sent = self
            .blockchain
            .until_slot(
                landing_slot,
                self.blockchain.send_and_confirm_without_bundle(settlement),
            )
            .await;
        match sent.map(|sent| sent.map_err(submission_error)) {
            Some(Ok(signature)) => {
                count("landed");
                Ok(signature)
            }
            Some(Err(reverted @ Error::Reverted { .. })) => {
                count("reverted");
                Err(reverted)
            }
            // The landing window ends at the deadline, so the RPC endpoint
            // gets no time.
            None if landing_slot >= deadline_slot => {
                count("not_landed");
                tracing::warn!("settlement did not land by the deadline, it may still land");
                Err(Error::DeadlineExceeded)
            }
            outcome => {
                count(if outcome.is_some() {
                    "failed"
                } else {
                    "not_landed"
                });
                tracing::warn!(
                    ?outcome,
                    landing_slot,
                    "settlement did not land through `sendTransaction`, falling back to the RPC \
                     endpoint"
                );
                self.submit_after_bundle(&[], settlement, deadline_slot)
                    .await
            }
        }
    }

    /// The creations to send in one bundle with the settlement. Creations that
    /// already landed are left out, since a bundle with an already processed
    /// transaction fails as a whole. With bundles off, or when the creations
    /// don't fit in one bundle with the settlement, this lands them all through
    /// the RPC endpoint before the node reaches `deadline_slot` and returns
    /// none.
    async fn bundled_creations(
        &self,
        creations: Vec<VersionedTransaction>,
        deadline_slot: u64,
    ) -> Result<Vec<VersionedTransaction>, Error> {
        if self.bundles.is_none() {
            self.land_creations(&creations, deadline_slot).await?;
            return Ok(Vec::new());
        }
        let signatures: Vec<Signature> = creations
            .iter()
            .map(|creation| creation.signatures.first().copied().unwrap_or_default())
            .collect();
        let known = self
            .blockchain
            .known_signatures(&signatures)
            .await
            .map_err(Error::Rpc)?;
        let pending: Vec<VersionedTransaction> = creations
            .into_iter()
            .zip(known)
            .filter(|(_, known)| !known)
            .map(|(creation, _)| creation)
            .collect();
        if pending.len() < MAX_BUNDLE_TRANSACTIONS {
            return Ok(pending);
        }
        self.land_creations(&pending, deadline_slot).await?;
        Ok(Vec::new())
    }

    /// Land the sponsored creation transactions before the node reaches
    /// `deadline_slot`. The settlement needs them confirmed first:
    /// `BeginSettle` reads the order PDAs, and the simulation runs against
    /// confirmed state. The transactions are independent, so they land
    /// concurrently. A send failure whose signature the cluster already knows
    /// means an earlier attempt landed the creation, which is success. A
    /// creation that landed but failed on chain also counts as known: the
    /// settlement then fails at the simulation over the missing order PDA.
    async fn land_creations(
        &self,
        creations: &[VersionedTransaction],
        deadline_slot: u64,
    ) -> Result<(), Error> {
        if creations.is_empty() {
            return Ok(());
        }
        futures::future::try_join_all(creations.iter().map(|creation| async move {
            let sent = self
                .blockchain
                .until_slot(
                    deadline_slot,
                    self.blockchain.send_and_confirm_transaction(creation),
                )
                .await
                .ok_or_else(|| {
                    if let Some(signature) = creation.signatures.first() {
                        tracing::warn!(
                            %signature,
                            "creation confirmation timed out, the transaction may still land"
                        );
                    }
                    Error::DeadlineExceeded
                })?;
            match sent {
                Ok(signature) => {
                    tracing::info!(%signature, "order creation submitted");
                    Ok(())
                }
                Err(error) => {
                    // A failed status check must not mask the send failure:
                    // treat it as not landed and surface the original error.
                    let landed = match creation.signatures.first() {
                        Some(signature) => self
                            .blockchain
                            .known_signatures(&[*signature])
                            .await
                            .ok()
                            .and_then(|known| known.first().copied())
                            .unwrap_or(false),
                        None => false,
                    };
                    if landed {
                        Ok(())
                    } else {
                        Err(Error::FailedToCreate(error))
                    }
                }
            }
        }))
        .await?;
        Ok(())
    }

    /// The priority fee for the settlement transaction, from the fees recently
    /// paid over the accounts it writes, at the limit it declares.
    async fn estimate_priority_fee(
        &self,
        resolved: &super::settlement::ResolvedSettlement,
        compute_unit_limit: u32,
    ) -> Result<priority_fee::Estimate, Error> {
        let writable = resolved.writable_accounts()?;
        let fees = self
            .blockchain
            .recent_prioritization_fees(&writable)
            .await
            .map_err(Error::Rpc)?;
        let estimate = self
            .priority_fee
            .estimate(&fees, Some(compute_unit_limit))?;
        metrics()
            .compute_unit_price
            .observe(estimate.compute_unit_price as f64);
        tracing::info!(
            compute_unit_price = estimate.compute_unit_price,
            priority_fee_lamports = estimate.lamports,
            "priority fee estimated"
        );
        Ok(estimate)
    }

    /// Whether the settlement locks a vote account. A failed lookup reads as
    /// no, so the settlement still goes out as a bundle.
    async fn locks_vote_account(&self, settlement: &VersionedTransaction) -> bool {
        // The settlement is a v1 transaction, which has no lookup tables, so
        // its static keys are all of its accounts.
        let accounts = settlement.message.static_account_keys().iter().copied();
        match self.blockchain.account_owners(accounts).await {
            Ok(owners) => owners.values().any(|owner| *owner == VOTE_PROGRAM),
            Err(err) => {
                tracing::warn!(?err, "account owner lookup failed, keeping the bundle");
                false
            }
        }
    }

    /// Simulate a settlement transaction before sending it. With `creations`,
    /// simulate them and the settlement as one bundle, settlement last, since
    /// the settlement reads the order accounts they create.
    async fn simulate_settlement(
        &self,
        creations: &[VersionedTransaction],
        transaction: &VersionedTransaction,
    ) -> Result<(), Error> {
        tracing::debug!("simulating settlement transaction");
        // The index of the last simulated transaction in the bundle (creations
        // first, settlement last), and its result.
        let (leg, simulation) = if creations.is_empty() {
            let simulation = self
                .blockchain
                .simulate_transaction(transaction)
                .await
                .map_err(Error::Rpc)?;
            (0, simulation)
        } else {
            self.simulate_bundle(&[creations, std::slice::from_ref(transaction)].concat())
                .await?
        };
        if let Some(err) = &simulation.err {
            // Creations come first, so a leg past them is the settlement.
            let failed = creations.get(leg).unwrap_or(transaction);
            // Log only the slot, the failed transaction's index (`leg`), its
            // program logs and its message. The returned error carries the
            // failure and its program error to the settle task's log. The
            // message has no signature, so nobody can broadcast the transaction
            // from this log.
            tracing::warn!(
                slot = %simulation.slot,
                leg,
                creations = creations.len(),
                logs = ?simulation.logs,
                tx_message = %BASE64_STANDARD.encode(failed.message.serialize()),
                "settlement simulation failed"
            );
            return Err(Error::SimulationFailed {
                program_error: simulation
                    .logs
                    .as_deref()
                    .and_then(|logs| ProgramError::from_logs(self.blockchain.program_id(), logs)),
                err: err.clone(),
            });
        }
        tracing::debug!("settlement simulation passed");
        Ok(())
    }

    /// Simulate `bundle` and return the index of the last transaction that
    /// ran, with its result. The simulation stops at the first failed
    /// transaction, so only that last result can hold an error. A full pass
    /// has one result per transaction.
    async fn simulate_bundle(
        &self,
        bundle: &[VersionedTransaction],
    ) -> Result<(usize, TransactionSimulation), Error> {
        let BundleSimulation { slot, mut results } = self
            .blockchain
            .simulate_bundle(bundle)
            .await
            .map_err(Error::Rpc)?;
        let executed = results.len();
        match results.pop() {
            Some(last) if last.err.is_some() || executed == bundle.len() => Ok((
                executed - 1,
                TransactionSimulation {
                    slot,
                    err: last.err,
                    logs: last.logs,
                },
            )),
            _ => Err(Error::IncompleteSimulation {
                executed,
                legs: bundle.len(),
            }),
        }
    }
}

/// The program whose instruction the error names. Programs are always static
/// keys, never loaded from a lookup table.
fn failing_program(transaction: &VersionedTransaction, err: &TransactionError) -> Option<Pubkey> {
    let TransactionError::InstructionError(index, _) = err else {
        return None;
    };
    let message = &transaction.message;
    let instruction = message.instructions().get(usize::from(*index))?;
    message
        .static_account_keys()
        .get(usize::from(instruction.program_id_index))
        .copied()
}

/// The program error of a failed bundle leg, from simulating the leg alone:
/// the bundle endpoint answers a failed leg without logs. Without the legs
/// before it the leg can fail differently, so only the same error counts. A
/// failed simulation names nothing.
async fn program_error_alone(
    blockchain: &Solana,
    transaction: &VersionedTransaction,
    err: &UiTransactionError,
) -> Option<ProgramError> {
    let simulation = blockchain
        .simulate_unsigned_transaction(transaction)
        .await
        .ok()?;
    if simulation.err.as_ref() != Some(err) {
        return None;
    }
    ProgramError::from_logs(blockchain.program_id(), simulation.logs.as_deref()?)
}

fn orders_by_uid(orders: &[Order]) -> HashMap<OrderUid, &Order> {
    orders.iter().map(|order| (order.uid, order)).collect()
}

/// The program settles exactly the orders passed to `BeginSettle`, so the
/// orders the solution does not fill must stay out of the settlement.
fn orders_with_trades(orders: Vec<Order>, solution: &Solution) -> Vec<Order> {
    orders
        .into_iter()
        .filter(|order| {
            solution
                .trades
                .iter()
                .any(|trade| trade.order_uid == order.uid)
        })
        .collect()
}

/// An error the competition reports to the API layer.
#[derive(Debug, thiserror::Error)]
#[expect(
    dead_code,
    reason = "TooManyPendingSettlements is pending the deferred admission semaphore check"
)]
pub(crate) enum Error {
    #[error("solver engine failed: {0}")]
    Solver(#[from] crate::infra::solver::Error),
    /// Never solved, or already settled.
    #[error("solution not available")]
    SolutionNotAvailable,
    #[error("submission deadline slot exceeded")]
    DeadlineExceeded,
    #[error("too many pending settlements")]
    TooManyPendingSettlements,
    /// A pre-submission RPC read failed; nothing was submitted.
    #[error("rpc request failed: {0}")]
    Rpc(#[source] cow_solana_rpc::Error),
    /// The buy token account lookup failed; nothing was solved. The error is
    /// shared because the cache hands the same failure to every engine
    /// waiting on the lookup.
    #[error("buy token account lookup failed: {0}")]
    BuyTokenAccounts(#[source] Arc<cow_solana_rpc::Error>),
    /// Sending or confirming failed, and the transaction may still land.
    #[error("failed to submit or confirm settlement: {err}")]
    FailedToSubmit {
        #[source]
        err: cow_solana_rpc::Error,
    },
    /// The settlement landed and failed on chain, so it cannot land again.
    #[error("settlement reverted: {err}")]
    Reverted {
        #[source]
        err: TransactionError,
    },
    #[error("failed to submit or confirm an order creation: {0}")]
    FailedToCreate(#[source] cow_solana_rpc::Error),
    /// The pre-submission simulation failed. The transaction was not sent.
    #[error("settlement simulation failed: {err}, program error {program_error:?}")]
    SimulationFailed {
        #[source]
        err: cow_solana_rpc::UiTransactionError,
        program_error: Option<ProgramError>,
    },
    /// The solve-time simulation did not answer within its share of the
    /// auction deadline.
    #[error("settlement simulation timed out")]
    SimulationTimedOut,
    /// The bundle simulation answered for fewer transactions than it was sent
    /// without naming a failure, so the settlement went unexecuted.
    #[error("bundle simulation executed {executed} of {legs} transactions without an error")]
    IncompleteSimulation { executed: usize, legs: usize },
    /// An encoded transaction exceeds the network's ceiling for its version.
    /// Nothing was sent.
    #[error("transaction is {size} bytes, over the {limit} limit")]
    TransactionTooLarge { size: u64, limit: u64 },
    /// The transaction's priority fee is over the configured budget. Nothing
    /// was sent.
    #[error(transparent)]
    PriorityFeeTooHigh(#[from] priority_fee::OverBudget),
    /// A transaction locks more accounts than the runtime allows. Nothing was
    /// sent.
    #[error("transaction locks {accounts} accounts, over the {MAX_TRANSACTION_ACCOUNTS} limit")]
    TooManyAccounts { accounts: usize },
    #[error("failed to resolve settlement accounts: {0}")]
    Resolve(#[from] super::settlement::ResolveError),
    #[error("failed to encode settlement: {0}")]
    Settlement(#[from] super::settlement::Error),
    /// The driver does not know whether the transaction reached the network.
    #[error("settle task panicked")]
    TaskPanicked,
}

/// Per-settlement observability: attempt outcomes and the built transaction's
/// footprint against the network's per-transaction ceilings.
#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "settlement")]
struct Metrics {
    /// Settlement attempts by final outcome and solver.
    #[metric(labels("outcome", "solver"))]
    outcomes: prometheus::IntCounterVec,
    /// Settlements sent as a bundle, by outcome and solver: `landed`,
    /// `reverted` (landed but failed), `failed` (no endpoint accepted the
    /// bundle, or a status check failed) and `not_landed` (didn't land in
    /// time). After `failed`, and after `not_landed` with slots left before the
    /// deadline, the driver falls back to the RPC endpoint.
    #[metric(labels("outcome", "solver"))]
    bundles: prometheus::IntCounterVec,
    /// Settlements that lock a vote account, sent to the bundle endpoints
    /// through `sendTransaction`, by outcome and solver. The outcomes mean the
    /// same as for `bundles`.
    #[metric(labels("outcome", "solver"))]
    vote_account_sends: prometheus::IntCounterVec,
    /// Solve-time settlement simulations by outcome and solver.
    #[metric(labels("outcome", "solver"))]
    solve_simulations: prometheus::IntCounterVec,
    /// Solve-time solutions by outcome and solver: kept, or the reason they
    /// were dropped, `fee_rejected` for a solution whose fill the solver fee
    /// cannot be applied to before the simulation, `protocol_fee_rejected`
    /// for one whose fill cannot take its protocol fees after the cut. The
    /// outcomes add up to the engine's deduplicated solutions.
    #[metric(labels("outcome", "solver"))]
    solve_solutions: prometheus::IntCounterVec,
    /// Solve-time reads of a solution's route prioritization fees by outcome
    /// and solver. A failed or timed out read prices the cut at the
    /// reserve's fees instead.
    #[metric(labels("outcome", "solver"))]
    solve_fee_reads: prometheus::IntCounterVec,
    /// Serialized settlement transaction size in bytes. The network rejects a
    /// v1 transaction over 4096 bytes.
    #[metric(buckets(1000., 1500., 2000., 2500., 3000., 3500., 4096.))]
    transaction_bytes: prometheus::Histogram,
    /// Settlement transaction account count. The runtime caps a transaction
    /// at 64.
    #[metric(buckets(16., 24., 32., 40., 48., 56., 64., 80.))]
    transaction_accounts: prometheus::Histogram,
    /// The compute unit limit the settlement declares. The maximum is 1.4M
    /// per transaction.
    #[metric(buckets(
        100_000., 200_000., 400_000., 800_000., 1_000_000., 1_200_000., 1_400_000.
    ))]
    compute_units: prometheus::Histogram,
    /// The transaction's compute unit price, in micro-lamports per unit.
    #[metric(buckets(1_000., 10_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000.))]
    compute_unit_price: prometheus::Histogram,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
}

/// Publishes every `settlement_outcomes` series of the solver at zero. A
/// series born with its first settlement starts at one, so `increase()`
/// misses that settlement.
fn init_outcomes(solver: &str) {
    for outcome in Outcome::iter() {
        metrics()
            .outcomes
            .with_label_values(&[outcome.into(), solver])
            .reset();
    }
}

/// Record the built transaction's footprint against the per-transaction bytes,
/// account, and compute-unit ceilings.
fn observe_transaction(transaction: &VersionedTransaction, compute_unit_limit: u32) {
    let metrics = metrics();
    if let Some(bytes) = encoded_size(transaction) {
        metrics.transaction_bytes.observe(bytes as f64);
    }
    metrics
        .transaction_accounts
        .observe(account_count(transaction) as f64);
    metrics.compute_units.observe(f64::from(compute_unit_limit));
}

/// The transaction's wire size, `None` when it does not serialize.
fn encoded_size(transaction: &VersionedTransaction) -> Option<u64> {
    wincode::serialized_size(transaction).ok()
}

/// Refuse a transaction over the network's byte ceiling for its version: v1
/// for the settlement, v0 for the autopilot's order creations. An RPC node
/// rejects a larger transaction before it simulates anything.
fn check_size(transaction: &VersionedTransaction) -> Result<(), Error> {
    let limit = match transaction.message {
        VersionedMessage::V1(_) => v1::MAX_TRANSACTION_SIZE as u64,
        // `solana_packet::PACKET_DATA_SIZE` without the dependency.
        VersionedMessage::Legacy(_) | VersionedMessage::V0(_) => 1232,
    };
    match encoded_size(transaction) {
        Some(size) if size > limit => Err(Error::TransactionTooLarge { size, limit }),
        _ => Ok(()),
    }
}

/// Total accounts a transaction resolves to: its static keys plus every
/// address loaded from its lookup tables.
fn account_count(transaction: &VersionedTransaction) -> usize {
    let message = &transaction.message;
    let loaded = message
        .address_table_lookups()
        .map(|lookups| {
            lookups
                .iter()
                .map(|lookup| lookup.writable_indexes.len() + lookup.readonly_indexes.len())
                .sum::<usize>()
        })
        .unwrap_or(0);
    message.static_account_keys().len() + loaded
}

/// The error of a failed send or confirmation. Only a landed failure proves
/// the transaction cannot land again.
fn submission_error(err: cow_solana_rpc::Error) -> Error {
    match err.kind() {
        cow_solana_rpc::ErrorKind::TransactionError(err) => Error::Reverted { err: err.clone() },
        _ => Error::FailedToSubmit { err },
    }
}

/// Whether the error proves the settlement fails on chain, as opposed to the
/// driver failing to find out. Only a proof drops a solution at solve time:
/// an unverified solution costs at most one failed settlement, a wrongly
/// dropped one costs the auction its best solution.
fn proves_failure(error: &Error) -> bool {
    match error {
        Error::Settlement(_)
        | Error::SimulationFailed { .. }
        | Error::TransactionTooLarge { .. }
        | Error::TooManyAccounts { .. } => true,
        Error::Resolve(error) => !matches!(error, ResolveError::Rpc(_)),
        _ => false,
    }
}

/// Every label [`outcome_label`] returns.
#[derive(strum::EnumIter, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum Outcome {
    Submitted,
    SolverFailed,
    SolutionUnavailable,
    DeadlineExceeded,
    Throttled,
    RpcFailed,
    SubmitFailed,
    Reverted,
    CreationFailed,
    SimulationFailed,
    SimulationTimedOut,
    SimulationIncomplete,
    TransactionTooLarge,
    PriorityFeeTooHigh,
    TooManyAccounts,
    ResolveFailed,
    InvalidSettlement,
    Panicked,
}

/// The metrics label for a finished settlement attempt.
fn outcome_label(result: &Result<Signature, Error>) -> &'static str {
    result
        .as_ref()
        .err()
        .map_or(Outcome::Submitted.into(), error_label)
}

fn error_label(error: &Error) -> &'static str {
    match error {
        Error::Solver(_) => Outcome::SolverFailed,
        Error::SolutionNotAvailable => Outcome::SolutionUnavailable,
        Error::DeadlineExceeded => Outcome::DeadlineExceeded,
        Error::TooManyPendingSettlements => Outcome::Throttled,
        Error::Rpc(_) => Outcome::RpcFailed,
        Error::BuyTokenAccounts(_) => Outcome::RpcFailed,
        Error::FailedToSubmit { .. } => Outcome::SubmitFailed,
        Error::Reverted { .. } => Outcome::Reverted,
        Error::FailedToCreate(_) => Outcome::CreationFailed,
        Error::SimulationFailed { .. } => Outcome::SimulationFailed,
        Error::SimulationTimedOut => Outcome::SimulationTimedOut,
        Error::IncompleteSimulation { .. } => Outcome::SimulationIncomplete,
        Error::TransactionTooLarge { .. } => Outcome::TransactionTooLarge,
        Error::PriorityFeeTooHigh(_) => Outcome::PriorityFeeTooHigh,
        Error::TooManyAccounts { .. } => Outcome::TooManyAccounts,
        Error::Resolve(_) => Outcome::ResolveFailed,
        // v1 compilation refuses more than 64 addresses, the account lock
        // limit, before the bundle's count runs.
        Error::Settlement(settlement::Error::InvalidMessage(
            v1::MessageError::TooManyAddresses,
        )) => Outcome::TooManyAccounts,
        Error::Settlement(_) => Outcome::InvalidSettlement,
        Error::TaskPanicked => Outcome::Panicked,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::infra::config,
        cow_solana_rpc::{MocksMap, RpcRequest, SEND_BUNDLE, SIMULATE_BUNDLE, SolanaRPC},
        serde_json::json,
        solana_sdk::instruction::InstructionError,
    };

    fn signed(byte: u8) -> VersionedTransaction {
        VersionedTransaction {
            signatures: vec![Signature::from([byte; 64])],
            message: Default::default(),
        }
    }

    /// A mock bundle endpoint that accepts the first `bundles` sends. It
    /// rejects the rest, because once its queue is empty the mock answers
    /// `sendBundle` without a bundle id.
    fn bundle_endpoint(bundles: usize) -> SolanaRPC {
        SolanaRPC::new_mock_with_mocks_map(MocksMap::from_iter(std::iter::repeat_n(
            (SEND_BUNDLE, json!("bundle id")),
            bundles,
        )))
    }

    /// A mock answer to a status check, one entry per signature, `null` for a
    /// signature the cluster doesn't know. Once its queue is empty, the mock
    /// reports every signature as landed and successful.
    fn statuses(statuses: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
        json!({
            "context": { "slot": 1 },
            "value": statuses.into_iter().collect::<Vec<_>>(),
        })
    }

    fn landed(err: Option<TransactionError>) -> serde_json::Value {
        json!({
            "slot": 1,
            "confirmations": null,
            "status": err.clone().map_or(json!({ "Ok": null }), |err| json!({ "Err": err })),
            "err": err,
            "confirmationStatus": "confirmed",
        })
    }

    /// A mock node answer that accepts `transaction`. Once its queue is empty,
    /// the mock accepts every transaction.
    fn taken(transaction: &VersionedTransaction) -> (RpcRequest, serde_json::Value) {
        (
            RpcRequest::SendTransaction,
            json!(transaction.signatures[0].to_string()),
        )
    }

    /// A mock node answer that rejects a transaction. It returns another
    /// transaction's signature, which the client treats as a failed send.
    fn refused() -> (RpcRequest, serde_json::Value) {
        taken(&signed(0xff))
    }

    /// How many of the mock solver's settlements sent through
    /// `sendTransaction` ended in `outcome`.
    fn vote_account_sends(outcome: &str) -> u64 {
        metrics()
            .vote_account_sends
            .with_label_values(&[outcome, "mock"])
            .get()
    }

    /// A competition whose node answers from `rpc` and that sends settlements
    /// as bundles to `endpoints`.
    async fn competition(rpc: MocksMap, endpoints: Vec<SolanaRPC>) -> Competition {
        let keypair = solana_testlib::temp_keypair();
        let solver = Solver::new(&config::Solver {
            name: "mock".to_owned(),
            endpoint: "http://127.0.0.1:1".parse().unwrap(),
            signer: cow_solana_signer::Config::Keypair(keypair.path().to_path_buf()),
            solve_every_nth_auction: None,
            fee_handler: FeeHandler::Solver,
            solver_fee_bps: None,
            max_native_shortfall_bps: None,
        })
        .await
        .unwrap();
        let bundles = Bundles {
            endpoints: Vec::new(),
            api_key: None,
            tip_accounts: vec![Pubkey::new_unique()],
            tip_lamports: 1_000_000,
            landing_slots: 8,
        };
        let blockchain = Solana::new(
            SolanaRPC::new_mock_with_mocks_map(rpc),
            Pubkey::new_unique(),
        )
        .with_bundle_endpoints(endpoints);
        Competition::new(
            solver,
            Arc::new(blockchain),
            Default::default(),
            PriorityFeePolicy::default(),
            Some(bundles),
        )
    }

    /// The bundle lands at the first status check, and that result is final,
    /// whether the settlement passed or failed. Nothing goes through the node:
    /// the rejection queued on it is still there afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_landed_bundle_stays_off_the_rpc_endpoint() {
        let settlement = signed(1);
        let submit = async |status: serde_json::Value| {
            let rpc = MocksMap::from_iter([
                refused(),
                (RpcRequest::GetSignatureStatuses, statuses([status])),
            ]);
            let competition = competition(rpc, vec![bundle_endpoint(1)]).await;
            let sent = competition.submit_bundle(&[], &settlement, 8, 100).await;
            assert!(
                competition
                    .blockchain
                    .send_and_confirm_transaction(&settlement)
                    .await
                    .is_err()
            );
            sent
        };
        assert_eq!(
            submit(landed(None)).await.unwrap(),
            settlement.signatures[0]
        );
        assert!(matches!(
            submit(landed(Some(TransactionError::AccountInUse))).await,
            Err(Error::Reverted { .. })
        ));
    }

    /// No endpoint accepts the bundle, so the settlement goes through the node
    /// right away, without waiting for the landing slot, and lands at the first
    /// status check. The node gets exactly one send: its second queued answer,
    /// a rejection, is still there afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_refused_bundle_goes_through_the_rpc_endpoint_at_once() {
        let settlement = signed(1);
        let competition = competition(
            MocksMap::from_iter([taken(&settlement), refused()]),
            vec![bundle_endpoint(0)],
        )
        .await;
        let start = tokio::time::Instant::now();
        assert_eq!(
            competition
                .submit_bundle(&[], &settlement, 8, 100)
                .await
                .unwrap(),
            settlement.signatures[0]
        );
        assert_eq!(start.elapsed(), Duration::from_millis(400));
        assert!(
            competition
                .blockchain
                .send_and_confirm_transaction(&settlement)
                .await
                .is_err()
        );
    }

    /// The node reaches the landing slot at its sixth slot read, 500ms in,
    /// after the bundle's only status check (at 400ms) found nothing. So the
    /// settlement goes through the node and lands at the next status check,
    /// 400ms later. The node gets exactly one send: its second queued answer, a
    /// rejection, is still there afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_bundle_that_does_not_land_in_time_goes_through_the_rpc_endpoint() {
        let settlement = signed(1);
        let slots = [0, 0, 0, 0, 0, 8].map(|slot| (RpcRequest::GetSlot, json!(slot)));
        let rpc = MocksMap::from_iter(slots.into_iter().chain([
            (RpcRequest::GetSignatureStatuses, statuses([json!(null)])),
            taken(&settlement),
            refused(),
        ]));
        let competition = competition(rpc, vec![bundle_endpoint(2)]).await;
        let start = tokio::time::Instant::now();
        assert_eq!(
            competition
                .submit_bundle(&[], &settlement, 8, 100)
                .await
                .unwrap(),
            settlement.signatures[0]
        );
        assert_eq!(start.elapsed(), Duration::from_millis(900));
        assert!(
            competition
                .blockchain
                .send_and_confirm_transaction(&settlement)
                .await
                .is_err()
        );
    }

    /// The landing slot is also the deadline, and the node is already there. So
    /// the driver answers `DeadlineExceeded` without sending the settlement
    /// through the node.
    #[tokio::test]
    async fn a_bundle_that_reaches_the_deadline_does_not_fall_back() {
        let settlement = signed(1);
        let rpc = MocksMap::from_iter([(RpcRequest::GetSlot, json!(8)), refused()]);
        assert!(matches!(
            competition(rpc, vec![bundle_endpoint(1)])
                .await
                .submit_bundle(&[], &settlement, 8, 8)
                .await,
            Err(Error::DeadlineExceeded)
        ));
    }

    /// The node is at the landing slot and rejects the settlement, as it would
    /// if the bundle had landed in the meantime. The driver then reads the
    /// settlement's status: landed is success, landed with an error is a
    /// revert, and no status is `FailedToSubmit`.
    #[tokio::test]
    async fn a_fallback_the_node_rejects_reads_the_settlement_status() {
        let settlement = signed(1);
        let submit = async |status: serde_json::Value| {
            let rpc = MocksMap::from_iter([
                (RpcRequest::GetSlot, json!(8)),
                refused(),
                (RpcRequest::GetSignatureStatuses, statuses([status])),
            ]);
            competition(rpc, vec![bundle_endpoint(1)])
                .await
                .submit_bundle(&[], &settlement, 8, 100)
                .await
        };
        assert_eq!(
            submit(landed(None)).await.unwrap(),
            settlement.signatures[0]
        );
        assert!(matches!(
            submit(landed(Some(TransactionError::AccountInUse))).await,
            Err(Error::Reverted { .. })
        ));
        assert!(matches!(
            submit(json!(null)).await,
            Err(Error::FailedToSubmit { .. })
        ));
    }

    /// The node answers every send with the settlement's signature, so it
    /// rejects the creation and would accept the settlement. The cluster
    /// doesn't know the creation either, so it counts as failed. Without
    /// bundles, a failed creation proves the settlement was never sent. After a
    /// bundle went out it doesn't, even if no endpoint accepted the bundle,
    /// since an endpoint's answer can get lost. So the driver answers
    /// `FailedToSubmit`.
    #[tokio::test(start_paused = true)]
    async fn a_creation_failing_in_the_fallback_reports_a_failed_submit() {
        let (creation, settlement) = (signed(1), signed(2));
        let rpc = MocksMap::from_iter([
            taken(&settlement),
            (RpcRequest::GetSignatureStatuses, statuses([json!(null)])),
        ]);
        assert!(matches!(
            competition(rpc, vec![bundle_endpoint(0)])
                .await
                .submit_bundle(&[creation], &settlement, 8, 100)
                .await,
            Err(Error::FailedToSubmit { .. })
        ));
    }

    /// No endpoint takes the settlement, so it counts as `failed` and goes
    /// through the node right away, without waiting for the landing slot, and
    /// lands at the first status check. The node gets exactly one send: its
    /// second queued answer, a rejection, is still there afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_settlement_no_endpoint_takes_goes_through_the_rpc_endpoint_at_once() {
        let settlement = signed(1);
        let endpoint = SolanaRPC::new_mock_with_mocks_map(MocksMap::from_iter([refused()]));
        let competition = competition(
            MocksMap::from_iter([taken(&settlement), refused()]),
            vec![endpoint],
        )
        .await;
        let start = tokio::time::Instant::now();
        assert_eq!(
            competition
                .submit_without_bundle(&settlement, 8, 100)
                .await
                .unwrap(),
            settlement.signatures[0]
        );
        assert_eq!(start.elapsed(), Duration::from_millis(400));
        assert_eq!(vote_account_sends("failed"), 1);
        assert!(
            competition
                .blockchain
                .send_and_confirm_transaction(&settlement)
                .await
                .is_err()
        );
    }

    /// An endpoint takes the settlement, but the node reaches the landing slot
    /// at its sixth slot read, 500ms in, after the only status check (at
    /// 400ms) found nothing. So the settlement counts as `not_landed`, also
    /// goes through the node and lands at the next status check, 400ms later.
    /// The node gets exactly one send: its second queued answer, a rejection,
    /// is still there afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_settlement_an_endpoint_does_not_land_in_time_goes_through_the_rpc_endpoint() {
        let settlement = signed(1);
        let slots = [0, 0, 0, 0, 0, 8].map(|slot| (RpcRequest::GetSlot, json!(slot)));
        let rpc = MocksMap::from_iter(slots.into_iter().chain([
            (RpcRequest::GetSignatureStatuses, statuses([json!(null)])),
            taken(&settlement),
            refused(),
        ]));
        let endpoint =
            SolanaRPC::new_mock_with_mocks_map(MocksMap::from_iter([taken(&settlement)]));
        let competition = competition(rpc, vec![endpoint]).await;
        let start = tokio::time::Instant::now();
        assert_eq!(
            competition
                .submit_without_bundle(&settlement, 8, 100)
                .await
                .unwrap(),
            settlement.signatures[0]
        );
        assert_eq!(start.elapsed(), Duration::from_millis(900));
        assert_eq!(vote_account_sends("not_landed"), 1);
        assert!(
            competition
                .blockchain
                .send_and_confirm_transaction(&settlement)
                .await
                .is_err()
        );
    }

    /// A settlement locks a vote account if the vote program owns one of its
    /// accounts. A failed lookup reads as no, which keeps the bundle.
    #[tokio::test]
    async fn spots_a_vote_account_among_the_settlement_accounts() {
        let settlement = VersionedTransaction {
            signatures: vec![Signature::from([1; 64])],
            message: VersionedMessage::Legacy(solana_sdk::message::Message {
                account_keys: vec![Pubkey::new_unique(), Pubkey::new_unique()],
                ..Default::default()
            }),
        };
        let owned_by = |owners: [Pubkey; 2]| {
            json!({
                "context": { "slot": 1 },
                "value": owners.map(|owner| json!({
                    "lamports": 1,
                    "data": ["", "base64"],
                    "owner": owner.to_string(),
                    "executable": false,
                    "rentEpoch": 0,
                    "space": 0,
                })),
            })
        };
        let locks = async |answer: serde_json::Value| {
            let rpc = MocksMap::from_iter([(RpcRequest::GetMultipleAccounts, answer)]);
            competition(rpc, vec![])
                .await
                .locks_vote_account(&settlement)
                .await
        };
        assert!(locks(owned_by([Pubkey::new_unique(), VOTE_PROGRAM])).await);
        assert!(!locks(owned_by([Pubkey::new_unique(), Pubkey::new_unique()])).await);
        assert!(!locks(json!("not an account list")).await);
    }

    /// A creation that already landed stays out of the bundle, since a bundle
    /// with a processed transaction fails as a whole. Three pending creations
    /// fit next to the settlement and come back for the bundle, unsent. With
    /// four, the settlement has no room, so all of them land through the node
    /// first, as all creations do with bundles off.
    #[tokio::test(start_paused = true)]
    async fn a_bundle_takes_the_creations_the_cluster_does_not_know() {
        let creations: Vec<_> = (1..=5).map(signed).collect();
        let known = |unknown: usize| {
            let unknown = std::iter::repeat_n(json!(null), unknown);
            MocksMap::from_iter([(
                RpcRequest::GetSignatureStatuses,
                statuses(std::iter::once(landed(None)).chain(unknown)),
            )])
        };
        let start = tokio::time::Instant::now();
        assert_eq!(
            competition(known(3), vec![])
                .await
                .bundled_creations(creations[..4].to_vec(), 100)
                .await
                .unwrap(),
            creations[1..4]
        );
        assert_eq!(start.elapsed(), Duration::ZERO);
        let mut unbundled = competition(MocksMap::default(), vec![]).await;
        unbundled.bundles = None;
        for competition in [competition(known(4), vec![]).await, unbundled] {
            let start = tokio::time::Instant::now();
            assert_eq!(
                competition
                    .bundled_creations(creations.clone(), 100)
                    .await
                    .unwrap(),
                []
            );
            assert_eq!(start.elapsed(), Duration::from_millis(400));
        }
    }

    /// A creation and its settlement simulate as one bundle. The simulation
    /// passes if both pass, fails if either fails, and gives no verdict if it
    /// stops before reaching the settlement.
    #[tokio::test]
    async fn a_settlement_simulates_behind_its_creations() {
        let (creation, settlement) = (signed(1), signed(2));
        let err = TransactionError::InstructionError(0, InstructionError::Custom(7));
        let simulate = async |legs: serde_json::Value| {
            let rpc = MocksMap::from_iter([(
                SIMULATE_BUNDLE,
                json!({ "context": { "slot": 1 }, "value": { "transactionResults": legs } }),
            )]);
            competition(rpc, vec![])
                .await
                .simulate_settlement(std::slice::from_ref(&creation), &settlement)
                .await
        };
        let passed = json!({ "err": null, "logs": [], "unitsConsumed": 1 });
        let failed = json!({ "err": err, "logs": null, "unitsConsumed": 1 });
        assert!(simulate(json!([passed, passed])).await.is_ok());
        assert!(matches!(
            simulate(json!([passed, failed])).await,
            Err(Error::SimulationFailed { .. })
        ));
        assert!(matches!(
            simulate(json!([failed])).await,
            Err(Error::SimulationFailed { .. })
        ));
        assert!(matches!(
            simulate(json!([passed])).await,
            Err(Error::IncompleteSimulation {
                executed: 1,
                legs: 2
            })
        ));
    }

    /// The bundle's v1 settlement counts its static keys; a v0 order creation
    /// adds the addresses it loads from lookup tables.
    #[test]
    fn counts_static_and_lookup_table_accounts() {
        let settlement = VersionedTransaction {
            signatures: vec![],
            message: VersionedMessage::V1(v1::Message {
                account_keys: vec![Pubkey::new_unique(); 3],
                ..Default::default()
            }),
        };
        assert_eq!(account_count(&settlement), 3);

        let lookup = |writable_indexes, readonly_indexes| {
            solana_sdk::message::v0::MessageAddressTableLookup {
                account_key: Pubkey::new_unique(),
                writable_indexes,
                readonly_indexes,
            }
        };
        let creation = VersionedTransaction {
            signatures: vec![],
            message: VersionedMessage::V0(solana_sdk::message::v0::Message {
                account_keys: vec![Pubkey::new_unique(); 3],
                address_table_lookups: vec![
                    lookup(vec![0, 1], vec![2, 3, 4]),
                    lookup(vec![], vec![0]),
                ],
                ..Default::default()
            }),
        };
        assert_eq!(account_count(&creation), 9);
    }

    /// A settlement v1 compilation refuses for its address count fails the
    /// lock limit the bundle check counts.
    #[test]
    fn labels_a_settlement_over_the_address_limit_as_too_many_accounts() {
        let error = Error::Settlement(settlement::Error::InvalidMessage(
            v1::MessageError::TooManyAddresses,
        ));
        assert_eq!(error_label(&error), "too_many_accounts");
    }

    /// A failed status from the cluster reads as a revert. A send the node
    /// rejects leaves the transaction's fate open.
    #[tokio::test(start_paused = true)]
    async fn only_a_landed_failure_reads_as_reverted() {
        let transaction = VersionedTransaction {
            signatures: vec![Signature::from([1; 64])],
            message: Default::default(),
        };
        let err = TransactionError::InstructionError(
            5,
            solana_sdk::instruction::InstructionError::Custom(3005),
        );
        let landed = json!({
            "context": { "slot": 1 },
            "value": [{
                "slot": 1,
                "confirmations": null,
                "status": { "Err": err },
                "err": err,
                "confirmationStatus": "finalized",
            }],
        });
        let confirm = async |sent: Signature| {
            let mocks = MocksMap::from_iter([
                (RpcRequest::SendTransaction, json!(sent.to_string())),
                (RpcRequest::GetSignatureStatuses, landed.clone()),
            ]);
            let solana = Solana::new(
                SolanaRPC::new_mock_with_mocks_map(mocks),
                Pubkey::new_unique(),
            );
            submission_error(
                solana
                    .send_and_confirm_transaction(&transaction)
                    .await
                    .unwrap_err(),
            )
        };
        assert!(matches!(
            confirm(transaction.signatures[0]).await,
            Error::Reverted { .. }
        ));
        // The node answers with another signature, which the client rejects.
        assert!(matches!(
            confirm(Signature::from([2; 64])).await,
            Error::FailedToSubmit { .. }
        ));
    }

    /// A bundle leg takes the program error of its simulation alone only when
    /// it fails alone with the same error.
    #[tokio::test]
    async fn names_a_bundle_leg_from_its_simulation_alone() {
        let program_id = Pubkey::new_unique();
        let custom = |index, code| {
            TransactionError::InstructionError(
                index,
                solana_sdk::instruction::InstructionError::Custom(code),
            )
        };
        let unauthorized = custom(2, 37);
        let alone = async |err: TransactionError| {
            let simulation = json!({
                "context": { "slot": 1 },
                "value": {
                    "err": err,
                    "logs": [format!("Program {program_id} failed: custom program error: 0x25")],
                },
            });
            let solana = Solana::new(
                SolanaRPC::new_mock_with_mocks_map(MocksMap::from_iter([(
                    RpcRequest::SimulateTransaction,
                    simulation,
                )])),
                program_id,
            );
            program_error_alone(
                &solana,
                &VersionedTransaction::default(),
                &unauthorized.clone().into(),
            )
            .await
        };
        assert_eq!(
            alone(unauthorized.clone()).await,
            Some(ProgramError {
                program: program_id,
                code: 37,
                name: Some("UnauthorizedSolver".to_owned()),
            })
        );
        assert_eq!(alone(custom(2, 6001)).await, None);
    }
}
