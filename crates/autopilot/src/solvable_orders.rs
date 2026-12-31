use {
    crate::{
        boundary::{self, SolvableOrders},
        domain::{self, auction::Price},
        fee_engine::{FeeEngineFees, warn_skipped_rules},
        infra::{self},
    },
    account_balances::{BalanceFetching, Query},
    alloy::primitives::{Address, U256},
    anyhow::{Context, Result},
    database::order_events::{
        OrderEventLabel,
        OrderFilterReason::{
            self,
            BannedUser,
            DustOrder,
            InFlight,
            InsufficientBalance,
            InvalidSignature,
            MissingNativePrice,
            UnsupportedToken,
        },
    },
    fee_engine::NativePrices,
    futures::FutureExt,
    model::{
        order::{Order, OrderKind, OrderUid},
        signature::Signature,
        time::now_in_epoch_seconds,
    },
    price_estimation::{native::to_normalized_price, native_price_cache::NativePriceUpdater},
    prometheus::{Histogram, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec},
    rayon::iter::{IntoParallelIterator, ParallelIterator},
    shared::{fee_engine::auction_native_price, remaining_amounts},
    std::{
        collections::{BTreeMap, HashMap, HashSet},
        future::Future,
        sync::Arc,
        time::{Duration, Instant},
    },
    token_info::DenyListedTokens,
    tokio::sync::Mutex,
    tracing::instrument,
};
#[derive(prometheus_metric_storage::MetricStorage)]
pub struct Metrics {
    /// Tracks success and failure of the solvable orders cache update task.
    #[metric(labels("result"))]
    auction_update: IntCounterVec,

    /// Time taken to update the solvable orders cache.
    #[metric(buckets(
        0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.75, 3.0, 3.5, 4, 5
    ))]
    auction_update_total_time: Histogram,

    /// Time spent on auction update individual stage.
    #[metric(
        labels("stage"),
        buckets(0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 0.75, 1.0)
    )]
    auction_update_stage_time: HistogramVec,

    /// Auction creations.
    auction_creations: IntCounter,

    /// Number of orders in the final auction.
    auction_solvable_orders: IntGauge,

    /// Auction filtered orders grouped by class.
    #[metric(labels("reason"))]
    auction_filtered_orders: IntGaugeVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
    }

    #[instrument(skip_all)]
    fn track_orders_in_final_auction(orders: &[&Order]) {
        let metrics = Metrics::get();
        metrics.auction_creations.inc();

        metrics
            .auction_solvable_orders
            .set(i64::try_from(orders.len()).unwrap_or(i64::MAX));
    }
}

/// Keeps track and updates the set of currently solvable orders.
/// For this we also need to keep track of user sell token balances for open
/// orders so this is retrievable as well.
/// The cache is updated in the background whenever a new block appears or when
/// the cache is explicitly notified that it should update for example because a
/// new order got added to the order book.
pub struct SolvableOrdersCache {
    min_order_validity_period: Duration,
    persistence: infra::Persistence,
    banned_users: Arc<order_validation::banned::Users>,
    balance_fetcher: Arc<dyn BalanceFetching>,
    deny_listed_tokens: DenyListedTokens,
    cache: Mutex<Option<Inner>>,
    native_price_estimator: Arc<NativePriceUpdater>,
    weth: Address,
    protocol_fees: Arc<FeeEngineFees>,
    penalty_cap_calculator: Option<Arc<domain::penalty_cap::PenaltyCapCalculator>>,
    surplus_capturing_jit_order_owners: Arc<Vec<Address>>,
    native_price_timeout: Duration,
    settlement_contract: Address,
    disable_order_balance_filter: bool,
    wrapper_cache: app_data::WrapperCache,
    /// Orders each filter reason removed in the previous update.
    filtered_orders: std::sync::Mutex<HashMap<OrderFilterReason, HashSet<OrderUid>>>,
}

type Balances = HashMap<Query, U256>;

struct Inner {
    auction: domain::RawAuctionData,
    solvable_orders: boundary::SolvableOrders,
}

impl SolvableOrdersCache {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        min_order_validity_period: Duration,
        persistence: infra::Persistence,
        banned_users: Arc<order_validation::banned::Users>,
        balance_fetcher: Arc<dyn BalanceFetching>,
        deny_listed_tokens: DenyListedTokens,
        native_price_estimator: Arc<NativePriceUpdater>,
        weth: Address,
        protocol_fees: Arc<FeeEngineFees>,
        penalty_cap_calculator: Option<Arc<domain::penalty_cap::PenaltyCapCalculator>>,
        surplus_capturing_jit_order_owners: Arc<Vec<Address>>,
        native_price_timeout: Duration,
        settlement_contract: Address,
        disable_order_balance_filter: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            min_order_validity_period,
            persistence,
            banned_users,
            balance_fetcher,
            deny_listed_tokens,
            cache: Mutex::new(None),
            native_price_estimator,
            weth,
            protocol_fees,
            penalty_cap_calculator,
            surplus_capturing_jit_order_owners,
            native_price_timeout,
            settlement_contract,
            disable_order_balance_filter,
            wrapper_cache: app_data::WrapperCache::new(20_000),
            filtered_orders: Default::default(),
        })
    }

    pub async fn current_auction(&self) -> Option<domain::RawAuctionData> {
        self.cache
            .lock()
            .await
            .as_ref()
            .map(|inner| inner.auction.clone())
    }

    /// Manually update solvable orders. Usually called by the background
    /// updating task.
    ///
    /// Usually this method is called from update_task. If it isn't, which is
    /// the case in unit tests, then concurrent calls might overwrite each
    /// other's results.
    #[instrument(skip_all)]
    pub async fn update(&self, block: u64, store_events: bool) -> Result<()> {
        let start = Instant::now();

        let _timer = observe::metrics::metrics()
            .on_auction_overhead_start("autopilot", "update_solvabe_orders");

        let db_solvable_orders = self
            .timed_future("get_solvable_orders", self.get_solvable_orders())
            .await?;
        tracing::trace!("fetched solvable orders from db");

        let orders: Vec<&Order> = db_solvable_orders
            .orders
            .values()
            .map(|order| order.as_ref())
            .collect();

        let mut invalid_order_uids = HashMap::new();
        let mut filtered_order_events: Vec<(OrderUid, OrderFilterReason)> = Vec::new();

        let balance_filter_exempt_orders: HashSet<_> =
            self.timed("balance_filter_exemptions", || {
                orders
                    .iter()
                    // ERC-1271 orders already skip the balance check.
                    .filter(|order| !matches!(order.signature, Signature::Eip1271(_)))
                    .filter(|order| {
                        self.wrapper_cache.has_wrappers(
                            &order.data.app_data,
                            order.metadata.full_app_data.as_deref(),
                        )
                    })
                    .map(|order| order.metadata.uid)
                    .collect()
            });

        let (balances, orders, in_flight) = self
            .timed_future("fetch_and_filter", async {
                let queries = orders
                    .iter()
                    .map(|o| Query::from_order(o))
                    .collect::<Vec<_>>();
                tokio::join!(
                    self.fetch_balances(queries),
                    self.filter_invalid_orders(orders, &mut invalid_order_uids),
                    self.timed_future("in_flight_orders", self.fetch_in_flight_orders(block)),
                )
            })
            .await;

        let orders = self.timed("order_filtering", || {
            // Remove in-flight orders - already won a previous auction, being
            // settled on-chain.
            let (orders, removed) = filter_out_in_flight_orders(orders, &in_flight);
            self.track_filtered_orders(InFlight, &removed);
            filtered_order_events.extend(removed.into_iter().map(|uid| (uid, InFlight)));
            // It's possible that some orders got marked as invalid due to
            // missing balance or so, but the order is perfectly fine if it's
            // in-flight
            invalid_order_uids.retain(|uid, _| !in_flight.contains(uid));

            if self.disable_order_balance_filter {
                orders
            } else {
                let (orders, removed) = orders_with_balance(
                    orders,
                    &balances,
                    self.settlement_contract,
                    &balance_filter_exempt_orders,
                );
                self.track_filtered_orders(InsufficientBalance, &removed);
                invalid_order_uids
                    .extend(removed.into_iter().map(|uid| (uid, InsufficientBalance)));

                let (orders, removed) = filter_dust_orders(orders, &balances, &self.wrapper_cache);
                self.track_filtered_orders(DustOrder, &removed);
                filtered_order_events.extend(removed.into_iter().map(|uid| (uid, DustOrder)));

                orders
            }
        });

        // create auction
        let (orders, removed, mut prices) = self
            .timed_future(
                "get_orders_with_native_prices",
                get_orders_with_native_prices(
                    orders,
                    &self.native_price_estimator,
                    self.native_price_timeout,
                    self.penalty_cap_calculator
                        .as_ref()
                        .map(|calculator| calculator.usd_reference_token())
                        .into_iter()
                        .chain([self.protocol_fees.usd_reference_token().address]),
                ),
            )
            .await;
        tracing::trace!("fetched native prices for solvable orders");
        // WETH's native price is 1 by definition — insert it directly to
        // support ETH wrap when required.
        prices
            .entry(self.weth)
            .or_insert_with(|| to_normalized_price(1.0).unwrap());
        if let Some(calculator) = &self.penalty_cap_calculator
            && let Some(price) = prices.get(&calculator.usd_reference_token())
        {
            calculator.set_usd_price(*price);
        }
        self.track_filtered_orders(MissingNativePrice, &removed);
        filtered_order_events.extend(removed.into_iter().map(|uid| (uid, MissingNativePrice)));

        Metrics::track_orders_in_final_auction(&orders);

        if store_events {
            self.timed("store_events", || {
                self.store_events_by_reason(invalid_order_uids, OrderEventLabel::Invalid);
                self.store_events_by_reason(filtered_order_events, OrderEventLabel::Filtered);
            });
        }

        // Exclude any owner that already has an order in-flight (i.e. won a
        // previous auction and is being settled on-chain). A
        // surplus-capturing JIT order created on its behalf could
        // conflict with the settling order, so we drop the owner
        // from this auction until the in-flight order clears.
        let in_flight_owners: HashSet<Address> = in_flight
            .iter()
            .map(|uid| domain::OrderUid(uid.0).owner())
            .collect();
        let surplus_capturing_jit_order_owners: Vec<Address> = self
            .surplus_capturing_jit_order_owners
            .iter()
            .filter(|owner| !in_flight_owners.contains(*owner))
            .copied()
            .collect();
        // One time for the whole auction, so time-dependent fees are
        // consistent.
        let now = chrono::Utc::now();
        let usd_reference_token = self.protocol_fees.usd_reference_token();
        let usd_native_price = prices
            .get(&usd_reference_token.address)
            .map(|price| usd_reference_token.usd_native_price(price));
        let assemble_order = |order: &Order| {
            let quote = db_solvable_orders
                .quotes
                .get(&order.metadata.uid.into())
                .map(|quote| quote.as_ref().clone());
            let penalty_cap_native = self
                .penalty_cap_calculator
                .as_ref()
                .map(|calculator| calculator.calculate(order, &prices));
            let native_prices = NativePrices {
                sell_token: prices.get(&order.data.sell_token).map(auction_native_price),
                buy_token: prices.get(&order.data.buy_token).map(auction_native_price),
                usd: usd_native_price,
            };
            let (protocol_fees, skipped) =
                self.protocol_fees
                    .auction_fees(order, quote.as_ref(), native_prices, now);
            let order = boundary::order::to_domain(order, protocol_fees, quote, penalty_cap_native);
            (order, skipped)
        };
        let (orders, skipped): (Vec<_>, Vec<_>) =
            tracing::info_span!("assemble_orders").in_scope(|| {
                self.timed("assemble_orders", || {
                    // The orders do not depend on each other, so the rayon
                    // threads evaluate their fees in parallel. The order of
                    // the results stays the same.
                    orders.into_par_iter().map(assemble_order).unzip()
                })
            });
        warn_skipped_rules(skipped.into_iter().flatten());
        self.timed_future("update_cache", async {
            let auction = domain::RawAuctionData {
                block,
                orders,
                prices: prices
                    .into_iter()
                    .map(|(key, value)| {
                        Price::try_new(value.into()).map(|price| (key.into(), price))
                    })
                    .collect::<Result<_, _>>()?,
                surplus_capturing_jit_order_owners,
            };

            *self.cache.lock().await = Some(Inner {
                auction,
                solvable_orders: db_solvable_orders,
            });
            anyhow::Ok(())
        })
        .await?;

        tracing::debug!(%block, "updated current auction cache");
        Metrics::get()
            .auction_update_total_time
            .observe(start.elapsed().as_secs_f64());
        Ok(())
    }

    async fn fetch_in_flight_orders(&self, block: u64) -> HashSet<OrderUid> {
        self.persistence
            .fetch_in_flight_orders(block)
            .await
            .inspect_err(|err| tracing::warn!(?err, "failed to fetch in-flight orders"))
            .unwrap_or_default()
            .into_iter()
            .map(|uid| OrderUid(uid.0))
            .collect()
    }

    async fn fetch_balances(&self, queries: Vec<Query>) -> HashMap<Query, U256> {
        let fetched_balances = self
            .timed_future(
                "balance_filtering",
                self.balance_fetcher.get_balances(&queries),
            )
            .await;
        if self.disable_order_balance_filter {
            return Default::default();
        }

        tracing::trace!("fetched balances for solvable orders");
        queries
            .into_iter()
            .zip(fetched_balances)
            .filter_map(|(query, balance)| match balance {
                Ok(balance) => Some((query, balance)),
                Err(err) => {
                    tracing::warn!(
                        owner = ?query.owner,
                        token = ?query.token,
                        source = ?query.source,
                        error = ?err,
                        "failed to get balance"
                    );
                    None
                }
            })
            .collect()
    }

    /// Returns currently solvable orders.
    async fn get_solvable_orders(&self) -> Result<SolvableOrders> {
        let min_valid_to = now_in_epoch_seconds()
            + u32::try_from(self.min_order_validity_period.as_secs())
                .context("min_order_validity_period is not u32")?;

        // only build future while holding the lock but execute outside of lock
        let fetch_orders = {
            let lock = self.cache.lock().await;
            match &*lock {
                // Only use incremental query after cache already got
                // initialized because it's not optimized for very long
                // durations.
                Some(cache) => self
                    .persistence
                    .solvable_orders_after(
                        cache.solvable_orders.orders.clone(),
                        cache.solvable_orders.quotes.clone(),
                        cache.solvable_orders.fetched_from_db,
                        cache.solvable_orders.latest_settlement_block,
                        min_valid_to,
                    )
                    .boxed(),
                None => self.persistence.all_solvable_orders(min_valid_to).boxed(),
            }
        };

        let mut orders = fetch_orders.await?;

        // Move the checkpoint slightly back in time to mitigate race conditions
        // caused by inconsistencies of stored timestamps. See #2959 for more
        // details. This will cause us to fetch orders created or
        // cancelled in the buffer period multiple times but that is a
        // small price to pay for not missing orders.
        orders.fetched_from_db -= chrono::TimeDelta::seconds(60);
        Ok(orders)
    }

    /// Executed orders filtering in parallel.
    #[instrument(skip_all)]
    async fn filter_invalid_orders<'a>(
        &self,
        mut orders: Vec<&'a Order>,
        invalid_order_uids: &mut HashMap<OrderUid, OrderFilterReason>,
    ) -> Vec<&'a Order> {
        let presignature_pending_orders = find_presignature_pending_orders(&orders);

        let unsupported_token_orders = find_unsupported_tokens(&orders, &self.deny_listed_tokens);
        let banned_user_orders = self
            .timed_future(
                "banned_user_filtering",
                find_banned_user_orders(&orders, &self.banned_users),
            )
            .await;
        tracing::trace!("filtered invalid orders");

        self.track_filtered_orders(BannedUser, &banned_user_orders);
        self.track_filtered_orders(InvalidSignature, &presignature_pending_orders);
        self.track_filtered_orders(UnsupportedToken, &unsupported_token_orders);
        invalid_order_uids.extend(banned_user_orders.into_iter().map(|uid| (uid, BannedUser)));
        invalid_order_uids.extend(
            presignature_pending_orders
                .into_iter()
                .map(|uid| (uid, InvalidSignature)),
        );
        invalid_order_uids.extend(
            unsupported_token_orders
                .into_iter()
                .map(|uid| (uid, UnsupportedToken)),
        );

        orders.retain(|order| !invalid_order_uids.contains_key(&order.metadata.uid));
        orders
    }

    /// Sets the gauge of orders filtered for `reason` and logs the orders that
    /// entered or left `reason` since the previous update.
    #[instrument(skip_all)]
    fn track_filtered_orders(&self, reason: OrderFilterReason, orders: &[OrderUid]) {
        let (entered, left) =
            update_filtered_orders(&mut self.filtered_orders.lock().unwrap(), reason, orders);
        if !entered.is_empty() || !left.is_empty() {
            tracing::debug!(
                %reason,
                count = orders.len(),
                entered_count = entered.len(),
                left_count = left.len(),
                ?entered,
                ?left,
                "filtered orders"
            );
        }

        Metrics::get()
            .auction_filtered_orders
            .with_label_values(&[reason.as_str()])
            .set(i64::try_from(orders.len()).unwrap_or(i64::MAX));
    }

    pub fn track_auction_update(&self, result: &str) {
        Metrics::get()
            .auction_update
            .with_label_values(&[result])
            .inc();
    }

    /// Runs the future and collects runtime metrics.
    async fn timed_future<T>(&self, label: &str, fut: impl Future<Output = T>) -> T {
        let _timer = Metrics::get()
            .auction_update_stage_time
            .with_label_values(&[label])
            .start_timer();
        fut.await
    }

    /// Runs the closure and collects runtime metrics.
    fn timed<T>(&self, label: &str, f: impl FnOnce() -> T) -> T {
        let _timer = Metrics::get()
            .auction_update_stage_time
            .with_label_values(&[label])
            .start_timer();
        f()
    }

    fn store_events_by_reason(
        &self,
        orders: impl IntoIterator<Item = (OrderUid, OrderFilterReason)>,
        label: OrderEventLabel,
    ) {
        let mut by_reason: HashMap<OrderFilterReason, Vec<OrderUid>> = HashMap::new();
        for (uid, reason) in orders {
            by_reason.entry(reason).or_default().push(uid);
        }
        for (reason, uids) in by_reason {
            self.persistence.store_order_events_owned(
                uids,
                |uid| domain::OrderUid(uid.0),
                label,
                Some(reason),
            );
        }
    }
}

/// Stores `orders` as filtered for `reason` and returns the ones that entered
/// and left `reason` since the previous call.
fn update_filtered_orders(
    filtered: &mut HashMap<OrderFilterReason, HashSet<OrderUid>>,
    reason: OrderFilterReason,
    orders: &[OrderUid],
) -> (Vec<OrderUid>, Vec<OrderUid>) {
    let previous = filtered
        .insert(reason, orders.iter().copied().collect())
        .unwrap_or_default();
    let current = &filtered[&reason];
    let entered = current.difference(&previous).copied().collect();
    let left = previous.difference(current).copied().collect();
    (entered, left)
}

/// Finds all orders whose owners, receivers or account that placed the order
/// onchain are in the set of "banned" users.
async fn find_banned_user_orders(
    orders: &[&Order],
    banned_users: &order_validation::banned::Users,
) -> Vec<OrderUid> {
    fn users_to_check(order: &Order) -> impl Iterator<Item = Address> {
        // only check the receiver if it's actually different from the owner
        let receiver = order.data.receiver.resolve(order.metadata.owner);
        let receiver_check = receiver.ne(&order.metadata.owner).then_some(receiver);

        std::iter::once(order.metadata.owner)
            .chain(receiver_check)
            .chain(order.metadata.onchain_user)
    }

    let banned = banned_users
        .banned(orders.iter().flat_map(|order| users_to_check(order)))
        .await;
    orders
        .iter()
        .filter_map(|order| {
            users_to_check(order)
                .any(|addr| banned.contains(&addr))
                .then_some(order.metadata.uid)
        })
        .collect()
}

async fn get_native_prices(
    tokens: HashSet<Address>,
    native_price_estimator: &NativePriceUpdater,
    timeout: Duration,
) -> BTreeMap<Address, alloy::primitives::U256> {
    native_price_estimator
        .update_tokens_and_fetch_prices(tokens, timeout)
        .await
        .into_iter()
        .flat_map(|(token, result)| {
            let price = to_normalized_price(result.ok()?)?;
            Some((token, price))
        })
        .collect()
}

/// Finds orders with pending presignatures. EIP-1271 signature validation is
/// skipped entirely - the driver validates signatures before settlement.
fn find_presignature_pending_orders(orders: &[&Order]) -> Vec<OrderUid> {
    orders
        .iter()
        .filter(|order| {
            matches!(
                order.metadata.status,
                model::order::OrderStatus::PresignaturePending
            )
        })
        .map(|order| order.metadata.uid)
        .collect()
}

/// Removes orders that can't possibly be settled because there isn't enough
/// balance.
#[instrument(skip_all)]
fn orders_with_balance<'a>(
    mut orders: Vec<&'a Order>,
    balances: &Balances,
    settlement_contract: Address,
    filter_bypass_orders: &HashSet<OrderUid>,
) -> (Vec<&'a Order>, Vec<OrderUid>) {
    // Prefer newer orders over older ones.
    orders.sort_by_key(|order| std::cmp::Reverse(order.metadata.creation_date));
    let mut filtered_orders = vec![];
    let keep = |order: &Order| {
        // Skip balance check for all EIP-1271 orders (they can rely on
        // pre-interactions to unlock funds) or orders with wrappers
        // (wrappers produce the required balance at settlement time).
        if matches!(order.signature, Signature::Eip1271(_))
            || filter_bypass_orders.contains(&order.metadata.uid)
        {
            return true;
        }

        if order.data.receiver.as_custom() == Some(settlement_contract) {
            // TODO: replace with proper detection logic
            // for now we assume that all orders with the settlement contract
            // as the receiver are flashloan orders which unlock the necessary
            // funds via a pre-interaction that can't succeed in our balance
            // fetching simulation logic.
            return true;
        }

        let balance = match balances.get(&Query::from_order(order)) {
            None => return false,
            Some(balance) => *balance,
        };

        if order.data.partially_fillable && balance >= U256::ONE {
            return true;
        }

        let needed_balance = match order.data.sell_amount.checked_add(order.data.fee_amount) {
            None => return false,
            Some(balance) => balance,
        };
        balance >= needed_balance
    };

    orders.retain(|order| {
        if keep(order) {
            true
        } else {
            filtered_orders.push(order.metadata.uid);
            false
        }
    });
    (orders, filtered_orders)
}

/// Filters out dust orders i.e. partially fillable orders that, when scaled
/// have a 0 buy or sell amount.
fn filter_dust_orders<'a>(
    mut orders: Vec<&'a Order>,
    balances: &Balances,
    funding: &app_data::WrapperCache,
) -> (Vec<&'a Order>, Vec<OrderUid>) {
    let mut removed = vec![];
    let keep = |order: &Order| {
        if !order.data.partially_fillable {
            return true;
        }

        let balance = if let Some(balance) = balances.get(&Query::from_order(order)) {
            *balance
        } else {
            return false;
        };

        let flashloan_buy = order.data.kind == OrderKind::Buy
            && matches!(order.signature, Signature::Eip1271(_))
            && funding.has_flashloan(
                &order.data.app_data,
                order.metadata.full_app_data.as_deref(),
            );
        let remaining = if flashloan_buy {
            // The contract can get the sell tokens during settlement.
            remaining_amounts::Remaining::from_order(&order.into())
        } else {
            remaining_amounts::Remaining::from_order_with_balance(&order.into(), balance)
        };
        let Ok(remaining) = remaining else {
            return false;
        };

        let (Ok(sell_amount), Ok(buy_amount)) = (
            remaining.remaining(order.data.sell_amount),
            remaining.remaining(order.data.buy_amount),
        ) else {
            return false;
        };

        !sell_amount.is_zero() && !buy_amount.is_zero()
    };

    orders.retain(|order| {
        if keep(order) {
            true
        } else {
            removed.push(order.metadata.uid);
            false
        }
    });
    (orders, removed)
}

#[instrument(skip_all)]
async fn get_orders_with_native_prices<'a>(
    orders: Vec<&'a Order>,
    native_price_estimator: &NativePriceUpdater,
    timeout: Duration,
    extra_tokens: impl IntoIterator<Item = Address>,
) -> (
    Vec<&'a Order>,
    Vec<OrderUid>,
    BTreeMap<Address, alloy::primitives::U256>,
) {
    let mut traded_tokens = orders
        .iter()
        .flat_map(|order| [order.data.sell_token, order.data.buy_token])
        .collect::<HashSet<_>>();
    traded_tokens.extend(extra_tokens);

    let prices = get_native_prices(traded_tokens, native_price_estimator, timeout).await;

    // Filter orders so that we only return orders that have prices
    let mut removed_orders = vec![];
    let mut orders = orders;
    orders.retain(|order| {
        let both_prices_present = prices.contains_key(&order.data.sell_token)
            && prices.contains_key(&order.data.buy_token);
        if both_prices_present {
            true
        } else {
            removed_orders.push(order.metadata.uid);
            false
        }
    });

    (orders, removed_orders, prices)
}

fn find_unsupported_tokens(
    orders: &[&Order],
    deny_listed_tokens: &DenyListedTokens,
) -> Vec<OrderUid> {
    orders
        .iter()
        .filter_map(|order| {
            [&order.data.buy_token, &order.data.sell_token]
                .iter()
                .any(|token| deny_listed_tokens.contains(token))
                .then_some(order.metadata.uid)
        })
        .collect()
}

fn filter_out_in_flight_orders<'a>(
    mut orders: Vec<&'a Order>,
    in_flight: &HashSet<OrderUid>,
) -> (Vec<&'a Order>, Vec<OrderUid>) {
    let mut removed = vec![];
    orders.retain(|order| {
        if in_flight.contains(&order.metadata.uid) {
            removed.push(order.metadata.uid);
            false
        } else {
            true
        }
    });
    (orders, removed)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy::primitives::{Address, B256},
        eth_domain_types::Receiver,
        futures::FutureExt,
        maplit::{btreemap, hashset},
        model::order::{OrderBuilder, OrderData, OrderMetadata, OrderUid},
        price_estimation::{
            HEALTHY_PRICE_ESTIMATION_TIME,
            PriceEstimationError,
            native::MockNativePriceEstimating,
            native_price_cache::{
                ApproximationToken,
                Cache,
                CachingNativePriceEstimator,
                NativePriceUpdater,
            },
        },
        token_info::DenyListedTokens,
    };

    #[test]
    fn update_filtered_orders_reports_changes_per_reason() {
        let uids = |bytes: &[u8]| -> Vec<OrderUid> {
            bytes.iter().map(|byte| OrderUid([*byte; 56])).collect()
        };
        let mut filtered = HashMap::new();
        let mut update = |reason: OrderFilterReason, bytes: &[u8]| {
            update_filtered_orders(&mut filtered, reason, &uids(bytes))
        };

        assert_eq!(update(InsufficientBalance, &[1]), (uids(&[1]), vec![]));
        assert_eq!(update(InsufficientBalance, &[1, 2]), (uids(&[2]), vec![]));
        assert_eq!(update(InsufficientBalance, &[2]), (vec![], uids(&[1])));
        assert_eq!(update(DustOrder, &[1]), (uids(&[1]), vec![]));
        assert_eq!(update(InsufficientBalance, &[]), (vec![], uids(&[2])));
        assert_eq!(update(InsufficientBalance, &[]), (vec![], vec![]));
        assert_eq!(update(InsufficientBalance, &[2]), (uids(&[2]), vec![]));
    }

    #[tokio::test]
    async fn get_orders_with_native_prices_with_timeout() {
        let token1 = Address::repeat_byte(1);
        let token2 = Address::repeat_byte(2);
        let token3 = Address::repeat_byte(3);

        let orders = [
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token2)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token3)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
        ];

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf(move |token, _| *token == token1)
            .returning(|_, _| async { Ok(2.) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token2)
            .returning(|_, _| async { Err(PriceEstimationError::NoLiquidity) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token3)
            .returning(|_, _| async { Ok(0.25) }.boxed());

        let cache = Cache::new(Duration::from_secs(10), Default::default());
        let caching_estimator = CachingNativePriceEstimator::new(
            Box::new(native_price_estimator),
            cache,
            3,
            Default::default(),
            HEALTHY_PRICE_ESTIMATION_TIME,
        );
        let native_price_estimator =
            NativePriceUpdater::new(caching_estimator, Duration::MAX, Default::default());

        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (filtered_orders, _removed, prices) = get_orders_with_native_prices(
            orders_ref,
            &native_price_estimator,
            Duration::from_millis(100),
            None,
        )
        .await;
        assert_eq!(filtered_orders, [orders[1].as_ref()]);
        assert_eq!(
            prices,
            btreemap! {
                token1 => alloy::primitives::U256::from(2_000_000_000_000_000_000_u128),
                token3 => alloy::primitives::U256::from(250_000_000_000_000_000_u128),
            }
        );
    }

    #[tokio::test]
    async fn filters_orders_with_tokens_without_native_prices() {
        let token1 = Address::repeat_byte(1);
        let token2 = Address::repeat_byte(2);
        let token3 = Address::repeat_byte(3);
        let token4 = Address::repeat_byte(4);

        let orders = [
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token2)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token2)
                    .with_buy_token(token3)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token3)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token2)
                    .with_buy_token(token4)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
        ];

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf(move |token, _| *token == token1)
            .returning(|_, _| async { Ok(2.) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token2)
            .returning(|_, _| async { Err(PriceEstimationError::NoLiquidity) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token3)
            .returning(|_, _| async { Ok(0.25) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token4)
            .returning(|_, _| async { Ok(0.) }.boxed());

        let cache = Cache::new(Duration::from_secs(10), Default::default());
        let caching_estimator = CachingNativePriceEstimator::new(
            Box::new(native_price_estimator),
            cache,
            1,
            Default::default(),
            HEALTHY_PRICE_ESTIMATION_TIME,
        );
        let native_price_estimator = NativePriceUpdater::new(
            caching_estimator,
            Duration::from_millis(5),
            Default::default(),
        );

        // We'll have no native prices in this call. But set_tokens_to_update
        // will cause the background task to fetch them in the next cycle.
        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (alive_orders, _removed_orders, prices) = get_orders_with_native_prices(
            orders_ref,
            &native_price_estimator,
            Duration::ZERO,
            None,
        )
        .await;
        assert!(alive_orders.is_empty());
        assert!(prices.is_empty());

        // Wait for native prices to get fetched by the background task.
        tokio::time::sleep(tokio::time::Duration::from_millis(30)).await;

        // Now we have all the native prices we want.
        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (alive_orders, _removed_orders, prices) = get_orders_with_native_prices(
            orders_ref,
            &native_price_estimator,
            Duration::ZERO,
            None,
        )
        .await;

        assert_eq!(alive_orders, [orders[2].as_ref()]);
        assert_eq!(
            prices,
            btreemap! {
                token1 => alloy::primitives::U256::from(2_000_000_000_000_000_000_u128),
                token3 => alloy::primitives::U256::from(250_000_000_000_000_000_u128),
            }
        );
    }

    #[tokio::test]
    async fn check_native_price_approximations() {
        let token1 = Address::repeat_byte(1);
        let token2 = Address::repeat_byte(2);
        let token3 = Address::repeat_byte(3);

        let token_approx1 = Address::repeat_byte(4);
        let token_approx2 = Address::repeat_byte(5);

        let orders = [
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token2)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token2)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token3)
                    .with_buy_amount(alloy::primitives::U256::ONE)
                    .with_sell_amount(alloy::primitives::U256::ONE)
                    .build(),
            ),
        ];

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token3)
            .returning(|_, _| async { Ok(3.) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token_approx1)
            .returning(|_, _| async { Ok(40.) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .times(1)
            .withf(move |token, _| *token == token_approx2)
            .returning(|_, _| async { Ok(50.) }.boxed());

        let cache = Cache::new(Duration::from_secs(10), Default::default());
        let caching_estimator = CachingNativePriceEstimator::new(
            Box::new(native_price_estimator),
            cache,
            3,
            // Set to use native price approximations for the following tokens
            HashMap::from([
                (token1, ApproximationToken::same_decimals(token_approx1)),
                (token2, ApproximationToken::same_decimals(token_approx2)),
            ]),
            HEALTHY_PRICE_ESTIMATION_TIME,
        );
        let native_price_estimator =
            NativePriceUpdater::new(caching_estimator, Duration::MAX, Default::default());

        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (alive_orders, _removed_orders, prices) = get_orders_with_native_prices(
            orders_ref,
            &native_price_estimator,
            Duration::from_secs(10),
            None,
        )
        .await;
        assert!(
            alive_orders
                .iter()
                .copied()
                .eq(orders.iter().map(Arc::as_ref))
        );
        assert_eq!(
            prices,
            btreemap! {
                token1 => alloy::primitives::U256::from(40_000_000_000_000_000_000_u128),
                token2 => alloy::primitives::U256::from(50_000_000_000_000_000_000_u128),
                token3 => alloy::primitives::U256::from(3_000_000_000_000_000_000_u128),
            }
        );
    }

    #[tokio::test]
    async fn filters_banned_users() {
        let banned = Address::repeat_byte(0xba);
        let allowed = Address::repeat_byte(1);
        let banned_users = hashset!(banned);

        // (owner, receiver, onchain_user) — exercise every combination of which
        // field pulls a banned address in. `Address::ZERO` means "no custom
        // receiver" (settlement contract pays the owner).
        let cases = [
            // 0: nothing banned → keep
            (allowed, Address::ZERO, None),
            // 1: all three fields set but clean → keep
            (allowed, allowed, Some(allowed)),
            // 2: owner banned → filter
            (banned, Address::ZERO, None),
            // 3: receiver banned → filter
            (allowed, banned, None),
            // 4: onchain_user banned → filter
            (allowed, Address::ZERO, Some(banned)),
            // 5: every field banned → filter (once)
            (banned, banned, Some(banned)),
        ];

        let orders = cases
            .into_iter()
            .enumerate()
            .map(|(i, (owner, receiver, onchain_user))| {
                Arc::new(Order {
                    metadata: OrderMetadata {
                        owner,
                        onchain_user,
                        uid: OrderUid([i as u8; 56]),
                        ..Default::default()
                    },
                    data: OrderData {
                        receiver: Receiver::new(receiver),
                        buy_amount: alloy::primitives::U256::ONE,
                        sell_amount: alloy::primitives::U256::ONE,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            })
            .collect::<Vec<_>>();

        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let banned_user_orders = find_banned_user_orders(
            &orders_ref,
            &order_validation::banned::Users::from_set(banned_users),
        )
        .await;
        assert_eq!(
            banned_user_orders,
            [
                OrderUid([2; 56]),
                OrderUid([3; 56]),
                OrderUid([4; 56]),
                OrderUid([5; 56]),
            ],
        );
    }

    #[test]
    fn finds_presignature_pending_orders() {
        let presign_uid = OrderUid::from_parts(B256::repeat_byte(1), Address::repeat_byte(11), 1);
        let orders = [
            // PresignaturePending order - should be found
            Arc::new(Order {
                metadata: OrderMetadata {
                    uid: presign_uid,
                    status: model::order::OrderStatus::PresignaturePending,
                    ..Default::default()
                },
                ..Default::default()
            }),
            // EIP-1271 order - not PresignaturePending
            Arc::new(Order {
                metadata: OrderMetadata {
                    uid: OrderUid::from_parts(B256::repeat_byte(2), Address::repeat_byte(22), 2),
                    ..Default::default()
                },
                signature: Signature::Eip1271(vec![2, 2]),
                ..Default::default()
            }),
            // Regular order - not PresignaturePending
            Arc::new(Order {
                metadata: OrderMetadata {
                    uid: OrderUid::from_parts(B256::repeat_byte(3), Address::repeat_byte(33), 3),
                    ..Default::default()
                },
                ..Default::default()
            }),
        ];

        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let pending_orders = find_presignature_pending_orders(&orders_ref);
        assert_eq!(pending_orders, vec![presign_uid]);
    }

    #[test]
    fn filter_unsupported_tokens_() {
        let token0 = Address::with_last_byte(0);
        let token1 = Address::with_last_byte(1);
        let token2 = Address::with_last_byte(2);
        let deny_listed_tokens = DenyListedTokens::new(vec![token0]);
        let orders = [
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token0)
                    .with_buy_token(token1)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token1)
                    .with_buy_token(token2)
                    .build(),
            ),
            Arc::new(
                OrderBuilder::default()
                    .with_sell_token(token0)
                    .with_buy_token(token2)
                    .build(),
            ),
        ];
        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let unsupported_tokens_orders = find_unsupported_tokens(&orders_ref, &deny_listed_tokens);
        assert_eq!(
            unsupported_tokens_orders,
            [orders[0].metadata.uid, orders[2].metadata.uid]
        );
    }

    #[test]
    fn orders_with_balance_() {
        let settlement_contract = Address::repeat_byte(1);
        let orders = [
            // enough balance for sell and fee
            Arc::new(Order {
                data: OrderData {
                    sell_token: Address::with_last_byte(2),
                    sell_amount: alloy::primitives::U256::ONE,
                    fee_amount: alloy::primitives::U256::ONE,
                    partially_fillable: false,
                    ..Default::default()
                },
                ..Default::default()
            }),
            // missing fee balance
            Arc::new(Order {
                data: OrderData {
                    sell_token: Address::with_last_byte(3),
                    sell_amount: alloy::primitives::U256::ONE,
                    fee_amount: alloy::primitives::U256::ONE,
                    partially_fillable: false,
                    ..Default::default()
                },
                ..Default::default()
            }),
            // at least 1 partially fillable balance
            Arc::new(Order {
                data: OrderData {
                    sell_token: Address::with_last_byte(4),
                    sell_amount: alloy::primitives::U256::from(2),
                    fee_amount: alloy::primitives::U256::ZERO,
                    partially_fillable: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
            // 0 partially fillable balance
            Arc::new(Order {
                data: OrderData {
                    sell_token: Address::with_last_byte(5),
                    sell_amount: alloy::primitives::U256::from(2),
                    fee_amount: alloy::primitives::U256::ZERO,
                    partially_fillable: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
            // considered flashloan order because of special receiver
            Arc::new(Order {
                data: OrderData {
                    sell_token: Address::with_last_byte(6),
                    sell_amount: alloy::primitives::U256::from(200),
                    fee_amount: alloy::primitives::U256::ZERO,
                    partially_fillable: true,
                    receiver: Receiver::new(settlement_contract),
                    ..Default::default()
                },
                ..Default::default()
            }),
        ];
        let balances = [
            (Query::from_order(&orders[0]), U256::from(2)),
            (Query::from_order(&orders[1]), U256::from(1)),
            (Query::from_order(&orders[2]), U256::from(1)),
            (Query::from_order(&orders[3]), U256::from(0)),
            (Query::from_order(&orders[4]), U256::from(0)),
        ]
        .into_iter()
        .collect();
        let expected = &[0, 2, 4];

        let no_bypass: HashSet<OrderUid> = HashSet::new();
        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (alive_orders, _removed_orders) =
            orders_with_balance(orders_ref, &balances, settlement_contract, &no_bypass);
        assert_eq!(alive_orders.len(), expected.len());
        for index in expected {
            let found = alive_orders.iter().any(|o| o.data == orders[*index].data);
            assert!(found, "{}", index);
        }
    }

    fn partial_flashloan_buy() -> Order {
        let owner = Address::repeat_byte(2);
        let token = Address::repeat_byte(3);
        let document = serde_json::json!({
            "metadata": {
                "flashloan": {
                    "liquidityProvider": Address::repeat_byte(1),
                    "protocolAdapter": owner,
                    "receiver": owner,
                    "token": token,
                    "amount": "60000000"
                }
            }
        })
        .to_string();
        let mut order = OrderBuilder::default()
            .with_kind(OrderKind::Buy)
            .with_partially_fillable(true)
            .with_eip1271(owner, vec![])
            .with_receiver(Receiver::new(owner))
            .with_sell_token(Address::repeat_byte(4))
            .with_buy_token(token)
            .with_buy_amount(U256::from(60_030_000))
            .with_sell_amount(U256::from(30_000_000_000_000_000u64))
            .with_app_data(app_data::hash_full_app_data(document.as_bytes()))
            .build();
        order.metadata.full_app_data = Some(document);
        order
    }

    #[test]
    fn dust_filter_keeps_unfilled_flashloan_buys() {
        let funding = app_data::WrapperCache::new(10);
        let mut order = partial_flashloan_buy();
        let balances = Balances::from([(Query::from_order(&order), U256::ZERO)]);
        for bought in [0u64, 5_000_000] {
            order.metadata.executed_buy_amount = bought.into();
            let (orders, _) =
                orders_with_balance(vec![&order], &balances, Address::ZERO, &HashSet::new());
            let (kept, _) = filter_dust_orders(orders, &balances, &funding);
            assert_eq!(kept, [&order]);
        }

        order.metadata.executed_buy_amount = 60_030_000u64.into();
        let (_, removed) = filter_dust_orders(vec![&order], &balances, &funding);
        assert_eq!(removed, [order.metadata.uid]);

        // 5 USDC remains, but the sell amount rounds to zero.
        order.metadata.executed_buy_amount = 55_030_000u64.into();
        order.data.sell_amount = U256::from(3);
        let (_, removed) = filter_dust_orders(vec![&order], &balances, &funding);
        assert_eq!(removed, [order.metadata.uid]);
    }

    #[test]
    fn dust_filter_ignores_balance_only_for_eip1271_flashloan_buys() {
        let funding = app_data::WrapperCache::new(10);
        let order = partial_flashloan_buy();
        let mut ordinary = order.clone();
        ordinary.metadata.full_app_data = None;
        ordinary.data.app_data = Default::default();
        let mut sell = order.clone();
        sell.data.kind = OrderKind::Sell;
        let mut presigned = order.clone();
        presigned.signature = Signature::PreSign;

        for balance in [U256::ZERO, U256::ONE] {
            let balances = Balances::from([(Query::from_order(&order), balance)]);
            let (kept, _) = filter_dust_orders(
                vec![&order, &ordinary, &sell, &presigned],
                &balances,
                &funding,
            );
            assert_eq!(kept, [&order]);
        }
        let balances = Balances::from([(Query::from_order(&ordinary), ordinary.data.sell_amount)]);
        let (kept, _) = filter_dust_orders(vec![&ordinary], &balances, &funding);
        assert_eq!(kept, [&ordinary]);
        let (_, removed) = filter_dust_orders(vec![&order], &Balances::new(), &funding);
        assert_eq!(removed, [order.metadata.uid]);
    }

    #[test]
    fn eip1271_and_wrapper_orders_skip_balance_filtering() {
        let settlement_contract = Address::repeat_byte(1);

        // EIP-1271 order (should skip balance check)
        let eip1271_order = Arc::new(Order {
            data: OrderData {
                sell_token: Address::with_last_byte(7),
                sell_amount: alloy::primitives::U256::from(10),
                fee_amount: alloy::primitives::U256::from(5),
                partially_fillable: false,
                ..Default::default()
            },
            signature: Signature::Eip1271(vec![1, 2, 3]),
            metadata: OrderMetadata {
                uid: OrderUid::from_parts(B256::repeat_byte(6), Address::repeat_byte(66), 6),
                ..Default::default()
            },
            ..Default::default()
        });

        // Order with wrappers in bypass set (should skip balance check)
        let wrapper_order_uid =
            OrderUid::from_parts(B256::repeat_byte(7), Address::repeat_byte(77), 7);
        let wrapper_order = Arc::new(Order {
            data: OrderData {
                sell_token: Address::with_last_byte(8),
                sell_amount: alloy::primitives::U256::from(10),
                fee_amount: alloy::primitives::U256::from(5),
                partially_fillable: false,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid: wrapper_order_uid,
                ..Default::default()
            },
            ..Default::default()
        });

        // Regular ECDSA order without wrappers (should be filtered)
        let regular_order = Arc::new(Order {
            data: OrderData {
                sell_token: Address::with_last_byte(9),
                sell_amount: alloy::primitives::U256::from(10),
                fee_amount: alloy::primitives::U256::from(5),
                partially_fillable: false,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid: OrderUid::from_parts(B256::repeat_byte(8), Address::repeat_byte(88), 8),
                ..Default::default()
            },
            ..Default::default()
        });

        let orders = [
            regular_order.clone(),
            eip1271_order.clone(),
            wrapper_order.clone(),
        ];
        let balances: Balances = Default::default(); // No balances

        // EIP-1271 order and wrapper order should be retained, regular order
        // filtered
        let wrapper_set = HashSet::from([wrapper_order_uid]);
        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (alive_orders, _removed_orders) =
            orders_with_balance(orders_ref, &balances, settlement_contract, &wrapper_set);
        assert_eq!(alive_orders.len(), 2);
        assert!(
            alive_orders
                .iter()
                .any(|o| o.metadata.uid == eip1271_order.metadata.uid)
        );
        assert!(
            alive_orders
                .iter()
                .any(|o| o.metadata.uid == wrapper_order.metadata.uid)
        );

        // Without wrapper set, only EIP-1271 order should be retained
        let empty_set: HashSet<OrderUid> = HashSet::new();
        let orders_ref = orders.iter().map(|o| o.as_ref()).collect::<Vec<_>>();
        let (alive_orders, _removed_orders) =
            orders_with_balance(orders_ref, &balances, settlement_contract, &empty_set);
        assert_eq!(alive_orders.len(), 1);
        assert_eq!(alive_orders[0].metadata.uid, eip1271_order.metadata.uid);
    }
}
