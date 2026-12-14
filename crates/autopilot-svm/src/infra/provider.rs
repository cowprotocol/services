//! Auction provider backed by the indexer-written tables.

use {
    crate::{
        domain::{auction::Order, cycle::SolanaCycle, fee::ProtocolFees},
        infra::{db, order_events, prices::NativePrices},
        run_loop::{AuctionProvider, NextAuction},
    },
    async_trait::async_trait,
    chain_types::solana::{IntentHash, Pubkey as ChainPubkey},
    cow_solana_rpc::SolanaRPC,
    database::solana::OrderEventLabel,
    solana_sdk::{account::Account, pubkey::Pubkey, rent::Rent},
    solana_token::{MintVerdict, MintVerdicts, receivable_or_creatable},
    spl_token_2022_interface::{
        extension::StateWithExtensions,
        state::{Account as TokenAccount, AccountState},
    },
    spl_token_interface::native_mint,
    sqlx::PgPool,
    std::{
        collections::{HashMap, HashSet},
        sync::{Arc, Mutex},
        time::{Duration, SystemTime, UNIX_EPOCH},
    },
};

/// The accounts banned from trading.
pub type BannedUsers = banned_users::Users<Pubkey>;

/// Cuts auctions from the open orders the indexer persisted.
pub struct DbAuctionProvider {
    pool: PgPool,
    rpc: SolanaRPC,
    /// Slots the indexer may lag behind the tip before cuts are skipped.
    max_indexer_lag: u64,
    prices: NativePrices,
    /// The settlement state PDA: the delegate a sell token account must
    /// approve for the settlement to pull from it.
    state_pda: Pubkey,
    /// The protocol fee policies each cut attaches to its orders.
    protocol_fees: ProtocolFees,
    /// The verdicts on the mints the cuts read so far.
    mints: MintVerdicts,
    /// The accounts whose orders stay out of every auction.
    banned_users: Arc<BannedUsers>,
    /// Block height of the last successful lookup.
    last_block_height: Mutex<Option<i64>>,
    /// How long an order may wait for its quote decision before a cut takes
    /// it without one.
    quote_link_grace_period: Duration,
    /// Orders each filter reason left out of the previous cut.
    filtered_orders: Mutex<HashMap<OrderFilterReason, HashSet<IntentHash>>>,
    /// The mints that no source priced in the previous priced cut.
    unpriced_tokens: Mutex<HashSet<Pubkey>>,
}

impl DbAuctionProvider {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        pool: PgPool,
        rpc: SolanaRPC,
        max_indexer_lag: u64,
        quote_link_grace_period: Duration,
        prices: NativePrices,
        state_pda: Pubkey,
        protocol_fees: ProtocolFees,
        banned_users: Arc<BannedUsers>,
    ) -> Self {
        Self {
            pool,
            rpc,
            max_indexer_lag,
            prices,
            state_pda,
            protocol_fees,
            mints: MintVerdicts::default(),
            banned_users,
            last_block_height: Mutex::default(),
            quote_link_grace_period,
            filtered_orders: Mutex::default(),
            unpriced_tokens: Mutex::default(),
        }
    }

    /// The chain's block height, falling back to the last one read when the
    /// lookup fails. `None` until a lookup succeeds. Block height only grows,
    /// so a creation deadline checked against an older one can keep an order
    /// that died since but never drops a live one.
    async fn block_height(&self) -> Option<i64> {
        match self.rpc.block_height().await {
            Ok(height) => {
                let height = Some(i64::try_from(u64::from(height)).unwrap_or(i64::MAX));
                *self.last_block_height.lock().unwrap() = height;
                height
            }
            Err(err) => {
                let last = *self.last_block_height.lock().unwrap();
                tracing::warn!(
                    ?err,
                    ?last,
                    "block height lookup failed, using the last one"
                );
                last
            }
        }
    }

    /// Drop orders of banned users, then orders whose settlement would revert:
    /// those on a mint the program cannot move, then those whose buy token
    /// account cannot receive the payout, then those whose sell token account
    /// cannot fund the sell amount. The mints without a cached verdict and both
    /// token accounts share one lookup. When it fails only the ban check runs,
    /// without the buy token accounts, and every other order passes. A doomed
    /// order then costs one failed settlement instead of the whole cut.
    async fn checked_orders(&self, orders: Vec<Order>) -> CheckedOrders {
        let lookup = self.mints.lookup(orders.iter().flat_map(token_mints));
        let buy_accounts = orders
            .iter()
            .map(|order| Pubkey::new_from_array(order.buy_token_account.0));
        let sell_accounts = orders
            .iter()
            .filter(|order| order.created_on_chain)
            .map(|order| Pubkey::new_from_array(order.sell_token_account.0));
        let accounts = match self
            .rpc
            .multiple_accounts(buy_accounts.chain(sell_accounts).chain(lookup.unread()))
            .await
        {
            Ok(accounts) => accounts,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "order account lookup failed, skipping the account checks"
                );
                let (orders, banned) =
                    orders_of_unbanned_users(orders, &self.banned_users, &HashMap::new()).await;
                return CheckedOrders {
                    orders,
                    banned,
                    ..Default::default()
                };
            }
        };
        let (orders, banned) =
            orders_of_unbanned_users(orders, &self.banned_users, &accounts).await;
        let verdicts = lookup.resolve(&accounts);
        let (orders, unsettleable) = settleable_orders(orders, &verdicts);
        let (orders, unreceivable) = receivable_orders(orders, &accounts, &verdicts);
        let (orders, unfunded) = funded_orders(orders, &accounts, &self.state_pda);
        CheckedOrders {
            orders,
            banned,
            unsettleable,
            unreceivable,
            unfunded,
        }
    }

    /// Record each pending sponsored order the cut drops for a dead creation,
    /// once: an `invalid` event and an info line, the same record a creation
    /// found dead at countersign gets. A failed read or write leaves the
    /// orders to the next cut.
    async fn record_dead_creations(&self, now: i64, block_height: i64) {
        let recorded = async {
            let uids: Vec<IntentHash> =
                db::unrecorded_dead_creations(&self.pool, now, block_height)
                    .await?
                    .into_iter()
                    .map(|uid| IntentHash(uid.0))
                    .collect();
            order_events::store(&self.pool, uids.iter().copied(), OrderEventLabel::Invalid).await?;
            anyhow::Ok(uids)
        };
        match recorded.await {
            Ok(uids) => {
                for order_uid in uids {
                    tracing::info!(%order_uid, "sponsored creation expired, dropping the order");
                }
            }
            Err(err) => tracing::warn!(?err, "failed to record dead sponsored creations"),
        }
    }

    /// Record the orders a cut leaves out for `reason`: the per-reason gauge,
    /// a `filtered` order event, and a debug line with the uids that entered
    /// or left `reason` since the previous cut. Every completed cut sets the
    /// gauge, so an empty reason reads zero. A skipped cut leaves the previous
    /// values in place.
    fn track_filtered_orders(&self, reason: OrderFilterReason, uids: Vec<IntentHash>) {
        metrics()
            .filtered_orders
            .with_label_values(&[reason.as_str()])
            .set(i64::try_from(uids.len()).unwrap_or(i64::MAX));
        let (entered, left) =
            update_filtered_orders(&mut self.filtered_orders.lock().unwrap(), reason, &uids);
        if !entered.is_empty() || !left.is_empty() {
            let strings = |uids: &[IntentHash]| -> Vec<String> {
                uids.iter().map(ToString::to_string).collect()
            };
            tracing::debug!(
                reason = reason.as_str(),
                count = uids.len(),
                entered_count = entered.len(),
                left_count = left.len(),
                entered = ?strings(&entered),
                left = ?strings(&left),
                "filtered orders"
            );
        }
        if !uids.is_empty() {
            order_events::store_detached(self.pool.clone(), uids, OrderEventLabel::Filtered);
        }
    }

    /// Logs a warning only for a mint that became unpriced in this cut. This
    /// stops a dead mint from logging on every cut.
    fn track_unpriced_tokens(&self, tokens: HashSet<Pubkey>) {
        metrics()
            .unpriced_tokens
            .set(i64::try_from(tokens.len()).unwrap_or(i64::MAX));
        let mut previous = self.unpriced_tokens.lock().unwrap();
        for token in tokens.difference(&previous) {
            tracing::warn!(%token, "no source prices the token, leaving its orders out of auctions");
        }
        *previous = tokens;
    }
}

/// Stores `uids` as filtered for `reason` and returns the ones that entered
/// and left `reason` since the previous call.
fn update_filtered_orders(
    filtered: &mut HashMap<OrderFilterReason, HashSet<IntentHash>>,
    reason: OrderFilterReason,
    uids: &[IntentHash],
) -> (Vec<IntentHash>, Vec<IntentHash>) {
    let previous = filtered
        .insert(reason, uids.iter().copied().collect())
        .unwrap_or_default();
    let current = &filtered[&reason];
    let entered = current.difference(&previous).copied().collect();
    let left = previous.difference(current).copied().collect();
    (entered, left)
}

/// Drop orders on a sell or buy mint the program cannot move. Returns the kept
/// orders and the uids of the dropped ones.
fn settleable_orders(
    orders: Vec<Order>,
    verdicts: &HashMap<Pubkey, MintVerdict>,
) -> (Vec<Order>, Vec<IntentHash>) {
    let (orders, unsettleable): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
        let unsettleable =
            token_mints(order).find_map(|mint| Some((mint, verdicts.get(&mint)?.err()?)));
        if let Some((mint, reason)) = unsettleable {
            tracing::debug!(
                order = %order.uid,
                %mint,
                %reason,
                "excluding order, the settlement program cannot move its mint"
            );
        }
        unsettleable.is_none()
    });
    (
        orders,
        unsettleable.into_iter().map(|order| order.uid).collect(),
    )
}

/// Drop orders whose buy token account cannot receive the payout at
/// `FinalizeSettle` and is not the missing associated token account of the
/// wallet it belongs to, the receiver or else the owner, which the settlement
/// creates under the buy mint's token program. A native SOL buy pays a wallet
/// instead, which must be missing or owned by the System Program and stay
/// rent-exempt after the payout. Returns the kept orders and the uids of the
/// dropped ones.
fn receivable_orders(
    orders: Vec<Order>,
    accounts: &HashMap<Pubkey, Account>,
    verdicts: &HashMap<Pubkey, MintVerdict>,
) -> (Vec<Order>, Vec<IntentHash>) {
    let (orders, unreceivable): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
        let account = Pubkey::new_from_array(order.buy_token_account.0);
        let found = accounts.get(&account);
        if order.buys_native_sol() {
            return receivable_native_payout(order, found);
        }
        let buy_mint = Pubkey::new_from_array(order.buy_token.0);
        receivable_or_creatable(
            found,
            &account,
            &buy_mint,
            &Pubkey::new_from_array(order.buy_account_owner().0),
            verdicts.get(&buy_mint).copied().and_then(Result::ok),
        )
    });
    (
        orders,
        unreceivable.into_iter().map(|order| order.uid).collect(),
    )
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after the unix epoch")
        .as_secs()
        .try_into()
        .expect("unix seconds fit i64")
}

#[async_trait]
impl AuctionProvider<SolanaCycle> for DbAuctionProvider {
    /// The order data is push-fed by the indexer, there is no cache to
    /// refresh.
    async fn sync_to_tip(&self, _tip: &u64) -> anyhow::Result<()> {
        Ok(())
    }

    async fn cut_auction(&self, tip: &u64) -> NextAuction<crate::domain::auction::Auction> {
        // An auction cut from a lagging indexer replays stale orders, so a
        // lag beyond the watermark skips the cycle. A failed read skips it
        // too, the in-flight hold needs the watermark.
        let indexed = match db::last_indexed_slot(&self.pool).await {
            Ok(Some(indexed)) if !indexer_lags(*tip, Some(indexed), self.max_indexer_lag) => {
                indexed
            }
            Ok(indexed) => {
                tracing::warn!(
                    tip,
                    ?indexed,
                    "the indexer lags beyond the watermark, skipping the cut"
                );
                metrics().lag_skipped_cuts.inc();
                return NextAuction::Stale;
            }
            Err(err) => {
                tracing::warn!(?err, "indexer slot read failed, skipping the cut");
                return NextAuction::Failed;
            }
        };
        // An order with a settlement in flight stays out until the indexer
        // has processed the settlement's deadline slot, so a second winner
        // does not settle it against a stale fill. A settlement landing past
        // its deadline cannot overfill, the program caps each order's fill.
        // A failed read skips the cut rather than cutting without the hold.
        // The hold is read before the orders: a trade the indexer commits in
        // between then releases an order the cut has not read yet, instead
        // of releasing one read with a stale `executed`.
        let tip_slot = i64::try_from(*tip).unwrap_or(i64::MAX);
        let processed = indexed.min(tip_slot);
        let held: HashSet<IntentHash> = match db::in_flight_orders(&self.pool, processed).await {
            Ok(uids) => uids.into_iter().map(|uid| IntentHash(uid.0)).collect(),
            Err(err) => {
                tracing::warn!(?err, "in-flight order lookup failed, skipping the cut");
                return NextAuction::Failed;
            }
        };
        let now = now_unix();
        // A pending sponsored order dies with its creation blockhash, so the
        // cut drops the dead ones.
        let block_height = self.block_height().await;
        // An order waiting for its quote decision stays out of the cut. One
        // that waited out the grace period is released right before the orders
        // are read and goes in without a quote. A failed release leaves the
        // waiting orders out and the cut goes on.
        match db::time_out_quote_holds(&self.pool, self.quote_link_grace_period).await {
            Ok(timed_out) => metrics().quote_holds_timed_out.inc_by(timed_out),
            Err(err) => tracing::warn!(?err, "failed to time out the quote holds"),
        }
        let orders = match db::cut(&self.pool, now, block_height).await {
            Ok(orders) => orders,
            Err(err) => {
                tracing::warn!(?err, "failed to cut the auction");
                return NextAuction::Failed;
            }
        };
        if let Some(height) = block_height {
            self.record_dead_creations(now, height).await;
        }
        let (orders, held_out): (Vec<_>, Vec<_>) = orders
            .into_iter()
            .partition(|order| !held.contains(&order.uid));
        self.track_filtered_orders(
            OrderFilterReason::InFlight,
            held_out.into_iter().map(|order| order.uid).collect(),
        );
        let (orders, unfillable) = fillable_orders(orders);
        self.track_filtered_orders(OrderFilterReason::ZeroRemainingLeg, unfillable);
        let (orders, unpayable) = payable_orders(orders);
        self.track_filtered_orders(OrderFilterReason::UnpayableNativeBuy, unpayable);
        let CheckedOrders {
            orders,
            banned,
            unsettleable,
            unreceivable,
            unfunded,
        } = self.checked_orders(orders).await;
        self.track_filtered_orders(OrderFilterReason::BannedUser, banned);
        self.track_filtered_orders(OrderFilterReason::UnsettleableMint, unsettleable);
        self.track_filtered_orders(OrderFilterReason::UnreceivableBuyTokenAccount, unreceivable);
        self.track_filtered_orders(OrderFilterReason::UnfundedSellTokenAccount, unfunded);
        if orders.is_empty() {
            // Without this reset, the gauges keep the values of the last priced
            // cut after its orders expire. Then the unpriced alert continues to
            // fire.
            self.track_filtered_orders(OrderFilterReason::MissingNativePrice, Vec::new());
            self.track_unpriced_tokens(HashSet::new());
            return NextAuction::Empty;
        }
        // A cut without prices would rank solutions on incomparable scores,
        // so a failed lookup skips the cycle instead. It counts as an empty
        // cut: only external sources fail it, and a restart cannot fix them.
        let tokens: HashSet<Pubkey> = orders
            .iter()
            .flat_map(|order| [order.sell_token, order.buy_token])
            .map(|token| Pubkey::new_from_array(token.0))
            .collect();
        let prices = match self.prices.prices(tokens.clone()).await {
            Ok(prices) => prices,
            Err(err) => {
                tracing::warn!(?err, "native price lookup failed, skipping the cut");
                return NextAuction::Empty;
            }
        };
        self.track_unpriced_tokens(
            tokens
                .into_iter()
                .filter(|token| !prices.contains_key(token))
                .collect(),
        );
        let (orders, unpriced) = priced_orders(orders, &prices);
        self.track_filtered_orders(OrderFilterReason::MissingNativePrice, unpriced);
        if orders.is_empty() {
            return NextAuction::Empty;
        }
        let cut_time = chrono::Utc::now();
        let orders = orders
            .into_iter()
            .map(|mut order| {
                order.protocol_fees = self.protocol_fees.policies(&order, cut_time);
                order
            })
            .collect();
        let mut auction = crate::domain::auction::Auction {
            id: 0,
            orders,
            native_prices: prices
                .into_iter()
                .map(|(token, price)| (ChainPubkey(token.to_bytes()), price))
                .collect(),
        };
        // The id must be durable before anything references it: windows and
        // the competition snapshot key on it, so a failed write skips the
        // cycle.
        let snapshot = auction_snapshot(*tip, &auction);
        auction.id = match db::replace_current_auction(&self.pool, tip_slot, &snapshot).await {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(?err, "failed to store the auction, skipping the cut");
                return NextAuction::Failed;
            }
        };
        NextAuction::Auction(auction)
    }
}

/// The stored auction body: the solver-facing content without the deadline,
/// which is only known at dispatch.
fn auction_snapshot(tip: u64, auction: &crate::domain::auction::Auction) -> serde_json::Value {
    serde_json::json!({
        "tipSlot": tip,
        "orders": auction
            .orders
            .iter()
            .map(|order| order.uid.to_string())
            .collect::<Vec<_>>(),
        "nativePrices": auction
            .native_prices
            .iter()
            .map(|(token, price)| {
                (
                    Pubkey::new_from_array(token.0).to_string(),
                    price.to_string(),
                )
            })
            .collect::<std::collections::HashMap<_, _>>(),
    })
}

/// The orders that pass the checks of an auction cut, and the uids of the
/// dropped orders by the check that drops them.
#[derive(Default)]
struct CheckedOrders {
    orders: Vec<Order>,
    /// The owner, the receiver, the buy token account, or the wallet that
    /// gets the payout is banned.
    banned: Vec<IntentHash>,
    /// The settlement program cannot move the sell or buy mint.
    unsettleable: Vec<IntentHash>,
    /// The buy token account cannot receive the payout.
    unreceivable: Vec<IntentHash>,
    /// The sell token account cannot fund the sell amount.
    unfunded: Vec<IntentHash>,
}

/// Why an auction cut leaves an order out.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum OrderFilterReason {
    /// A settlement from an earlier auction can still land.
    InFlight,
    /// The owner, the receiver, the buy token account, or the wallet that
    /// gets the payout is banned.
    BannedUser,
    /// A prior fill scaled a remaining leg down to zero.
    ZeroRemainingLeg,
    /// The settlement cannot pay out the native SOL buy.
    UnpayableNativeBuy,
    /// The settlement program cannot move the sell or buy mint.
    UnsettleableMint,
    /// The buy token account cannot receive the payout.
    UnreceivableBuyTokenAccount,
    /// The sell token account cannot fund the sell amount.
    UnfundedSellTokenAccount,
    /// No estimator prices the sell or buy token.
    MissingNativePrice,
}

impl OrderFilterReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::InFlight => "in_flight",
            Self::BannedUser => "banned_user",
            Self::ZeroRemainingLeg => "zero_remaining_leg",
            Self::UnpayableNativeBuy => "unpayable_native_buy",
            Self::UnsettleableMint => "unsettleable_mint",
            Self::UnreceivableBuyTokenAccount => "unreceivable_buy_token_account",
            Self::UnfundedSellTokenAccount => "unfunded_sell_token_account",
            Self::MissingNativePrice => "missing_native_price",
        }
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "auction_provider")]
struct Metrics {
    /// Orders the last auction cut left out, by reason.
    #[metric(labels("reason"))]
    filtered_orders: prometheus::IntGaugeVec,
    /// The number of distinct sell and buy mints in the last priced cut that
    /// no source prices. One wallet can put many orders on one dead mint. Thus
    /// this count tells a source outage apart from one unpriceable mint better
    /// than the `missing_native_price` order count.
    unpriced_tokens: prometheus::IntGauge,
    /// Auction cuts skipped because the indexer lags beyond the watermark.
    /// The loop keeps spinning and stays live through a skip, so this
    /// counter is the alerting signal for a stalled indexer.
    lag_skipped_cuts: prometheus::IntCounter,
    /// Orders released into the cuts without a quote decision, because they
    /// waited for it longer than the grace period.
    quote_holds_timed_out: prometheus::IntCounter,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
}

/// Drop orders whose owner, receiver, buy token account or payout wallet is
/// banned. Returns the kept orders and the uids of the dropped ones.
async fn orders_of_unbanned_users(
    orders: Vec<Order>,
    banned_users: &BannedUsers,
    accounts: &HashMap<Pubkey, Account>,
) -> (Vec<Order>, Vec<IntentHash>) {
    // An address can be there twice, which does no harm.
    let order_addresses = |order: &Order| {
        [
            Pubkey::new_from_array(order.owner.0),
            Pubkey::new_from_array(order.buy_account_owner().0),
            Pubkey::new_from_array(order.buy_token_account.0),
            payout_wallet(order, accounts),
        ]
    };
    let banned_addresses = banned_users
        .banned(orders.iter().flat_map(order_addresses))
        .await;
    let (orders, dropped): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
        !order_addresses(order)
            .iter()
            .any(|address| banned_addresses.contains(address))
    });

    (orders, dropped.into_iter().map(|order| order.uid).collect())
}

/// The wallet that gets the order's payout.
fn payout_wallet(order: &Order, accounts: &HashMap<Pubkey, Account>) -> Pubkey {
    let account = Pubkey::new_from_array(order.buy_token_account.0);
    solana_token::payout_wallet(
        accounts.get(&account),
        &account,
        &Pubkey::new_from_array(order.buy_token.0),
        &Pubkey::new_from_array(order.buy_account_owner().0),
    )
}

/// Whether the indexer's processed slot trails the tip beyond the allowed
/// lag. A missing slot means the indexer never wrote, which counts as
/// maximal lag.
fn indexer_lags(tip: u64, indexed: Option<i64>, max_lag: u64) -> bool {
    let Some(indexed) = indexed.and_then(|slot| u64::try_from(slot).ok()) else {
        return true;
    };
    tip.saturating_sub(indexed) > max_lag
}

/// The token mints an order moves: the sell mint, and the buy mint unless the
/// order buys native SOL.
fn token_mints(order: &Order) -> impl Iterator<Item = Pubkey> {
    let buy = (!order.buys_native_sol()).then_some(order.buy_token);
    std::iter::once(order.sell_token)
        .chain(buy)
        .map(|mint| Pubkey::new_from_array(mint.0))
}

/// Drop orders whose sell token account cannot fund a fill: their settlement
/// would revert at `BeginSettle`. A fill-or-kill order needs its whole sell
/// amount. A partially fillable one is scaled down to its balance, as on EVM,
/// and needs a balance that leaves both legs above zero: the driver drops an
/// order scaled to a zero leg, so sending it would only repeat every cut.
/// The kept orders carry the balance for the driver. A pending sponsored
/// order skips the check, its creation transaction can wrap and approve the
/// sell funds. Returns the kept orders and the uids of the dropped ones.
fn funded_orders(
    orders: Vec<Order>,
    accounts: &HashMap<Pubkey, Account>,
    state_pda: &Pubkey,
) -> (Vec<Order>, Vec<IntentHash>) {
    let mut unfunded = Vec::new();
    let funded = orders
        .into_iter()
        .filter_map(|mut order| {
            if !order.created_on_chain {
                return Some(order);
            }
            let balance = accounts
                .get(&Pubkey::new_from_array(order.sell_token_account.0))
                .map_or(0, |account| funded_sell_balance(account, &order, state_pda));
            order.sell_balance = Some(balance);
            let funded = if order.partially_fillable {
                !order.available().has_zero_leg()
            } else {
                balance >= order.sell_amount
            };
            if !funded {
                unfunded.push(order.uid);
                return None;
            }
            Some(order)
        })
        .collect();
    (funded, unfunded)
}

/// What the account can fund of the order's sell side: the amount both held
/// and approved to the settlement state PDA, in an initialized, unfrozen
/// account. A settlement-owned order sells a buffer the state PDA owns, so the
/// whole held amount funds it without an approval. Anything else funds nothing,
/// the pull at settlement fails.
fn funded_sell_balance(account: &Account, order: &Order, state_pda: &Pubkey) -> u64 {
    if ![spl_token_interface::ID, spl_token_2022_interface::ID].contains(&account.owner) {
        return 0;
    }
    StateWithExtensions::<TokenAccount>::unpack(&account.data).map_or(0, |state| {
        // `BeginSettle` rejects a sell account the order's owner doesn't own.
        if state.base.state != AccountState::Initialized
            || state.base.mint.to_bytes() != order.sell_token.0
            || state.base.owner.to_bytes() != order.owner.0
        {
            return 0;
        }
        if state.base.owner == *state_pda {
            return state.base.amount;
        }
        if Option::from(state.base.delegate) != Some(*state_pda) {
            return 0;
        }
        state.base.amount.min(state.base.delegated_amount)
    })
}

/// Drop orders a prior fill left with a leg scaled down to zero: no solver
/// can fill them, so they would go out in every cut until they expire.
/// Returns the kept orders and the uids of the dropped ones.
fn fillable_orders(orders: Vec<Order>) -> (Vec<Order>, Vec<IntentHash>) {
    let (fillable, unfillable): (Vec<_>, Vec<_>) = orders
        .into_iter()
        .partition(|order| !order.remaining().has_zero_leg());
    (
        fillable,
        unfillable.into_iter().map(|order| order.uid).collect(),
    )
}

/// Drop orders with a sell or buy token no estimator prices: a solution
/// trading them scores nothing, so they would go out in every cut until they
/// expire. Returns the kept orders and the uids of the dropped ones.
fn priced_orders(
    orders: Vec<Order>,
    prices: &HashMap<Pubkey, u64>,
) -> (Vec<Order>, Vec<IntentHash>) {
    let (priced, unpriced): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
        [order.sell_token, order.buy_token]
            .iter()
            .all(|token| prices.contains_key(&Pubkey::new_from_array(token.0)))
    });
    (
        priced,
        unpriced.into_iter().map(|order| order.uid).collect(),
    )
}

/// Drop native SOL buys that sell wSOL: they reach solvers as wSOL for wSOL.
/// Returns the kept orders and the uids of the dropped ones.
fn payable_orders(orders: Vec<Order>) -> (Vec<Order>, Vec<IntentHash>) {
    let (payable, unpayable): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
        !order.buys_native_sol() || order.sell_token.0 != native_mint::ID.to_bytes()
    });
    (
        payable,
        unpayable.into_iter().map(|order| order.uid).collect(),
    )
}

/// Whether `account` is a System Program wallet. Lamports paid to a program
/// or a sysvar revert the settlement, a program-owned account strands them.
fn receivable_wallet(account: &Account) -> bool {
    account.owner == solana_system_interface::program::ID
}

/// Whether `wallet` can take the order's native SOL payout. A credit that
/// leaves a wallet under its rent-exempt minimum reverts the settlement, so a
/// wallet under it takes only a fill-or-kill payout that lifts it over. That
/// payout is at least `buy_amount`. A missing wallet counts as empty.
fn receivable_native_payout(order: &Order, wallet: Option<&Account>) -> bool {
    // TODO: use the cluster's rent, refreshed periodically. The SDK default is
    // above it since SIMD-0437, so this floor also drops small payouts that
    // would settle.
    let (lamports, len) = wallet.map_or((0, 0), |wallet| (wallet.lamports, wallet.data.len()));
    let floor = Rent::default().minimum_balance(len);
    wallet.is_none_or(receivable_wallet)
        && (lamports >= floor
            || (!order.partially_fillable && lamports.saturating_add(order.buy_amount) >= floor))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::domain::auction::OrderKind,
        chain_types::solana::{AppData, IntentHash, NATIVE_SOL, Pubkey as ChainPubkey},
        cow_solana_rpc::{Mocks, RpcRequest},
        solana_sdk::program_pack::Pack,
        solana_testlib::{account_json, token_2022_mint},
        spl_token_2022_interface::extension::{
            BaseStateWithExtensionsMut,
            ExtensionType,
            non_transferable::NonTransferable,
        },
    };

    fn order(buy_token_account: [u8; 32], created_on_chain: bool) -> Order {
        Order {
            uid: IntentHash(buy_token_account),
            owner: ChainPubkey([0x22; 32]),
            receiver: None,
            sell_token: ChainPubkey([0x33; 32]),
            buy_token: ChainPubkey([0x44; 32]),
            sell_token_account: ChainPubkey([0x55; 32]),
            buy_token_account: ChainPubkey(buy_token_account),
            sell_amount: 1_000,
            buy_amount: 2_000,
            valid_to: 42,
            kind: OrderKind::Sell,
            partially_fillable: false,
            order_pda: ChainPubkey([0x77; 32]),
            app_data: AppData([0; 32]),
            created_on_chain,
            executed: 0,
            creation: None,
            sell_balance: None,
            quote: None,
            protocol_fees: Vec::new(),
            protocol_app_data: Default::default(),
        }
    }

    /// Nothing listens on the pool's port, so the detached event writes fail
    /// instead of landing anywhere.
    fn provider(mocks: Mocks) -> DbAuctionProvider {
        DbAuctionProvider::new(
            sqlx::PgPool::connect_lazy("postgresql://127.0.0.1:1/").unwrap(),
            SolanaRPC::new_mock_with_mocks(mocks),
            150,
            Duration::ZERO,
            NativePrices::seeded([]),
            Pubkey::new_from_array(crate::tests::STATE_PDA),
            ProtocolFees::default(),
            Arc::new(BannedUsers::none()),
        )
    }

    /// The associated token account of the wallet the order pays out to for
    /// the buy mint under `program`.
    fn associated_token_address(order: &Order, program: &Pubkey) -> Pubkey {
        spl_associated_token_account_interface::address::get_associated_token_address_with_program_id(
            &Pubkey::new_from_array(order.buy_account_owner().0),
            &Pubkey::new_from_array(order.buy_token.0),
            program,
        )
    }

    /// The lookup answers for the buy token accounts in candidate order:
    /// initialized with the buy mint, initialized with a wrong mint for a
    /// pending sponsored order and for a created one, absent at a custom
    /// receiver for a pending sponsored order, absent at a pending owner's
    /// associated token address, a lamports-only system account at another
    /// owner's associated token address. The created orders' sell token
    /// accounts follow, funded, one per owner, then the sell and buy mints.
    /// Only the two associated token accounts are the settlement's to create.
    /// Pending sponsored orders get the same check as any other.
    #[tokio::test]
    async fn drops_orders_with_unreceivable_buy_accounts() {
        let response = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [
                crate::tests::token_account_json([0x44; 32]),
                crate::tests::token_account_json([0x99; 32]),
                crate::tests::token_account_json([0x99; 32]),
                null,
                null,
                account_json(&Account::empty(890_880, &solana_system_interface::program::ID)),
                funded_sell_account(),
                crate::tests::sell_token_account_json(
                    [0x23; 32],
                    [0x33; 32],
                    1_000,
                    Some(1_000),
                    crate::tests::STATE_PDA,
                ),
                crate::tests::mint_account_json(6),
                crate::tests::mint_account_json(6),
            ],
        });
        let provider = provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]));
        let ata =
            associated_token_address(&order([0; 32], true), &spl_token_interface::ID).to_bytes();
        let prefunded = |buy_token_account| Order {
            owner: ChainPubkey([0x23; 32]),
            sell_token_account: ChainPubkey([0x56; 32]),
            ..order(buy_token_account, true)
        };
        let prefunded_ata =
            associated_token_address(&prefunded([0; 32]), &spl_token_interface::ID).to_bytes();
        let orders = vec![
            order([0x01; 32], true),
            order([0x02; 32], false),
            order([0x03; 32], true),
            order([0x04; 32], false),
            order(ata, false),
            prefunded(prefunded_ata),
        ];
        let CheckedOrders {
            orders: kept,
            unreceivable: dropped,
            ..
        } = provider.checked_orders(orders).await;
        let kept: Vec<[u8; 32]> = kept.iter().map(|order| order.buy_token_account.0).collect();
        assert_eq!(kept, [[0x01; 32], ata, prefunded_ata]);
        assert_eq!(
            dropped,
            [
                IntentHash([0x02; 32]),
                IntentHash([0x03; 32]),
                IntentHash([0x04; 32])
            ]
        );
    }

    /// A missing account at the receiver's associated token address is the
    /// settlement's to create, one at the owner's is not when the order names
    /// a receiver. The lookup reads the two accounts, then the sell and buy
    /// mints.
    #[tokio::test]
    async fn keeps_an_order_paying_to_a_receivers_missing_ata() {
        let response = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [
                null,
                null,
                crate::tests::mint_account_json(6),
                crate::tests::mint_account_json(6),
            ],
        });
        let provider = provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]));
        let received = |buy_token_account| Order {
            receiver: Some(ChainPubkey([0x23; 32])),
            ..order(buy_token_account, false)
        };
        let receivers_ata =
            associated_token_address(&received([0; 32]), &spl_token_interface::ID).to_bytes();
        let owners_ata =
            associated_token_address(&order([0; 32], false), &spl_token_interface::ID).to_bytes();
        let orders = vec![received(receivers_ata), received(owners_ata)];
        let CheckedOrders {
            orders: kept,
            unreceivable: dropped,
            ..
        } = provider.checked_orders(orders).await;
        let kept: Vec<_> = kept.iter().map(|order| order.uid).collect();
        assert_eq!(kept, [IntentHash(receivers_ata)]);
        assert_eq!(dropped, [IntentHash(owners_ata)]);
    }

    /// A native SOL buy pays its wallet directly: a missing or system-owned
    /// wallet receives it, an account of another program does not. The funded
    /// system wallet takes even a payout under the rent-exempt minimum. A
    /// pending sponsored native buy gets the same check. After the wallets the
    /// lookup reads the created orders' shared sell token account, funded, and
    /// only the sell mint.
    #[tokio::test]
    async fn native_buys_pay_system_wallets() {
        let system_wallet = serde_json::json!({
            "lamports": 1_000_000u64,
            "data": ["", "base64"],
            "owner": "11111111111111111111111111111111",
            "executable": false,
            "rentEpoch": 0u64,
            "space": 0u64,
        });
        let response = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [
                null,
                system_wallet,
                crate::tests::token_account_json([0x44; 32]),
                crate::tests::token_account_json([0x44; 32]),
                funded_sell_account(),
                crate::tests::mint_account_json(6),
            ],
        });
        let provider = provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]));
        let native = |wallet, created_on_chain| Order {
            buy_token: NATIVE_SOL,
            buy_amount: 1_000_000_000,
            ..order(wallet, created_on_chain)
        };
        let orders = vec![
            native([0x01; 32], true),
            Order {
                buy_amount: 1,
                ..native([0x02; 32], true)
            },
            native([0x03; 32], true),
            native([0x04; 32], false),
        ];
        let kept: Vec<[u8; 32]> = provider
            .checked_orders(orders)
            .await
            .orders
            .iter()
            .map(|order| order.buy_token_account.0)
            .collect();
        assert_eq!(kept, [[0x01; 32], [0x02; 32]]);
    }

    /// 1999 of 2000 bought leaves 1 to buy and scales the 1000 sell limit
    /// down to 0, so no solver can fill the order; 1998 leaves 1 to sell.
    #[test]
    fn drops_orders_with_a_remaining_leg_scaled_to_zero() {
        let buy = |executed| Order {
            kind: OrderKind::Buy,
            partially_fillable: true,
            executed,
            ..order([0x01; 32], true)
        };
        let orders = vec![order([0x01; 32], true), buy(1_998), buy(1_999)];
        let (kept, dropped) = fillable_orders(orders.clone());
        assert_eq!(kept, [orders[0].clone(), orders[1].clone()]);
        assert_eq!(dropped, [orders[2].uid]);
    }

    #[test]
    fn drops_orders_without_both_native_prices() {
        let prices = HashMap::from([
            (Pubkey::new_from_array([0x33; 32]), 1),
            (Pubkey::new_from_array([0x44; 32]), 1),
        ]);
        let orders = vec![
            order([0x01; 32], true),
            Order {
                buy_token: ChainPubkey([0x88; 32]),
                ..order([0x02; 32], true)
            },
            Order {
                sell_token: ChainPubkey([0x88; 32]),
                ..order([0x03; 32], true)
            },
        ];
        let (kept, dropped) = priced_orders(orders.clone(), &prices);
        assert_eq!(kept, [orders[0].clone()]);
        assert_eq!(dropped, [orders[1].uid, orders[2].uid]);
    }

    /// Native SOL buys that sell wSOL stay out. Other native buys pass whatever
    /// their amount, and so do token buys selling wSOL.
    #[test]
    fn drops_native_buys_the_settlement_cannot_pay() {
        let wsol = ChainPubkey(native_mint::ID.to_bytes());
        let native = Order {
            buy_token: NATIVE_SOL,
            buy_amount: 1,
            ..order([0x01; 32], true)
        };
        let orders = vec![
            native.clone(),
            Order {
                partially_fillable: true,
                ..native.clone()
            },
            Order {
                sell_token: wsol,
                ..native
            },
            Order {
                sell_token: wsol,
                ..order([0x02; 32], true)
            },
        ];
        let (kept, dropped) = payable_orders(orders.clone());
        assert_eq!(
            kept,
            [orders[0].clone(), orders[1].clone(), orders[3].clone()]
        );
        assert_eq!(dropped.len(), 1);
    }

    /// A wallet at the rent-exempt minimum takes any payout, partial fills
    /// included. A wallet under it, or a missing one, takes only a
    /// fill-or-kill payout that lifts it over. The minimum grows with the
    /// wallet's data.
    #[test]
    fn native_payouts_leave_wallets_rent_exempt() {
        let floor = Rent::default().minimum_balance(0);
        let native = |buy_amount, partially_fillable| Order {
            buy_token: NATIVE_SOL,
            buy_amount,
            partially_fillable,
            ..order([0x01; 32], true)
        };
        let funded = |lamports, len| {
            Account::new_with_data(
                lamports,
                vec![0; len],
                &solana_system_interface::program::ID,
            )
        };
        let cases = [
            (None, native(floor, false), true),
            (None, native(floor - 1, false), false),
            (None, native(u64::MAX, true), false),
            (Some(funded(floor, 0)), native(1, true), true),
            (Some(funded(floor - 1, 0)), native(u64::MAX, false), true),
            (Some(funded(floor - 1_000, 0)), native(1_000, false), true),
            (Some(funded(floor - 1_000, 0)), native(999, false), false),
            (Some(funded(floor - 1_000, 0)), native(1_000, true), false),
            (Some(funded(floor, 8)), native(1, false), false),
        ];
        for (wallet, order, receivable) in cases {
            assert_eq!(
                receivable_native_payout(&order, wallet.as_ref()),
                receivable,
                "{wallet:?} {order:?}"
            );
        }
    }

    /// An order stays out when its owner, its receiver, its buy token account
    /// or the wallet that owns that account is banned.
    #[tokio::test]
    async fn drops_orders_of_banned_users() {
        let banned = ChainPubkey([0x99; 32]);
        let banned_users = BannedUsers::from_set(HashSet::from([Pubkey::new_from_array(banned.0)]));
        let kept = order([0x01; 32], true);
        let banned_owner = Order {
            owner: banned,
            ..order([0x02; 32], true)
        };
        let banned_receiver = Order {
            receiver: Some(banned),
            ..order([0x03; 32], true)
        };
        let banned_account = Order {
            buy_token_account: banned,
            ..order([0x05; 32], true)
        };
        let banned_payout = order([0x04; 32], true);
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount {
            mint: Pubkey::new_from_array(banned_payout.buy_token.0),
            owner: Pubkey::new_from_array(banned.0),
            state: AccountState::Initialized,
            ..TokenAccount::default()
        }
        .pack_into_slice(&mut data);
        let accounts = HashMap::from([(
            Pubkey::new_from_array(banned_payout.buy_token_account.0),
            Account {
                owner: spl_token_interface::ID,
                data,
                ..Account::default()
            },
        )]);

        let (orders, dropped) = orders_of_unbanned_users(
            vec![
                kept.clone(),
                banned_owner.clone(),
                banned_receiver.clone(),
                banned_account.clone(),
                banned_payout.clone(),
            ],
            &banned_users,
            &accounts,
        )
        .await;

        assert_eq!(orders, vec![kept]);
        assert_eq!(
            dropped,
            vec![
                banned_owner.uid,
                banned_receiver.uid,
                banned_account.uid,
                banned_payout.uid
            ]
        );
    }

    /// The gauge reads the last cut's count, zero once the reason clears.
    #[tokio::test]
    async fn tracks_filtered_orders_per_reason() {
        let provider = provider(Mocks::default());
        let gauge = || {
            metrics()
                .filtered_orders
                .with_label_values(&[OrderFilterReason::InFlight.as_str()])
                .get()
        };
        provider
            .track_filtered_orders(OrderFilterReason::InFlight, vec![IntentHash([0x01; 32]); 2]);
        assert_eq!(gauge(), 2);
        provider.track_filtered_orders(OrderFilterReason::InFlight, Vec::new());
        assert_eq!(gauge(), 0);
    }

    #[tokio::test]
    async fn tracks_unpriced_tokens() {
        let provider = provider(Mocks::default());
        let tokens = HashSet::from([Pubkey::new_unique(), Pubkey::new_unique()]);
        provider.track_unpriced_tokens(tokens.clone());
        assert_eq!(metrics().unpriced_tokens.get(), 2);
        assert_eq!(*provider.unpriced_tokens.lock().unwrap(), tokens);
        provider.track_unpriced_tokens(HashSet::new());
        assert_eq!(metrics().unpriced_tokens.get(), 0);
    }

    #[test]
    fn update_filtered_orders_reports_changes_per_reason() {
        let uids = |bytes: &[u8]| -> Vec<IntentHash> {
            bytes.iter().map(|byte| IntentHash([*byte; 32])).collect()
        };
        let mut filtered = HashMap::new();
        let mut update = |reason: OrderFilterReason, bytes: &[u8]| {
            update_filtered_orders(&mut filtered, reason, &uids(bytes))
        };
        let (unfunded, in_flight) = (
            OrderFilterReason::UnfundedSellTokenAccount,
            OrderFilterReason::InFlight,
        );

        assert_eq!(update(unfunded, &[1]), (uids(&[1]), vec![]));
        assert_eq!(update(unfunded, &[1, 2]), (uids(&[2]), vec![]));
        assert_eq!(update(unfunded, &[2]), (vec![], uids(&[1])));
        assert_eq!(update(in_flight, &[1]), (uids(&[1]), vec![]));
        assert_eq!(update(unfunded, &[]), (vec![], uids(&[2])));
        assert_eq!(update(unfunded, &[]), (vec![], vec![]));
        assert_eq!(update(unfunded, &[2]), (uids(&[2]), vec![]));
    }

    /// A failed lookup (here a malformed response) keeps every order.
    #[tokio::test]
    async fn keeps_all_orders_when_the_lookup_fails() {
        let provider = provider(Mocks::from([(
            RpcRequest::GetMultipleAccounts,
            serde_json::json!("not an account list"),
        )]));
        let orders = vec![order([0x01; 32], true)];
        let CheckedOrders {
            orders: kept,
            unsettleable,
            unreceivable,
            unfunded,
            ..
        } = provider.checked_orders(orders).await;
        assert_eq!(
            (
                kept.len(),
                unsettleable.len(),
                unreceivable.len(),
                unfunded.len()
            ),
            (1, 0, 0, 0)
        );
    }

    /// The cut drops the order of a banned owner for the ban, when the lookup
    /// succeeds and when it fails.
    #[tokio::test]
    async fn checked_orders_drops_banned_users() {
        let banned_order = order([0x01; 32], true);
        let banned = Pubkey::new_from_array(banned_order.owner.0);
        // The lookup reads the buy token account, the sell token account,
        // then the sell and buy mints.
        let found = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [null, null, null, null],
        });
        for response in [found, serde_json::json!("not an account list")] {
            let provider = DbAuctionProvider {
                banned_users: Arc::new(BannedUsers::from_set(HashSet::from([banned]))),
                ..provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]))
            };
            let CheckedOrders {
                orders: kept,
                banned: dropped,
                unsettleable,
                unreceivable,
                unfunded,
            } = provider.checked_orders(vec![banned_order.clone()]).await;
            assert!(kept.is_empty());
            assert_eq!(dropped, [banned_order.uid]);
            assert_eq!(
                (unsettleable.len(), unreceivable.len(), unfunded.len()),
                (0, 0, 0)
            );
        }
    }

    /// The sell token account of `order()`, holding and approving its sell
    /// amount.
    fn funded_sell_account() -> serde_json::Value {
        crate::tests::sell_token_account_json(
            [0x22; 32],
            [0x33; 32],
            1_000,
            Some(1_000),
            crate::tests::STATE_PDA,
        )
    }

    /// A created fill-or-kill order needs its full sell amount both held and
    /// approved in an initialized account of its sell mint, under either
    /// token program; a partially filled one needs only its remainder. A
    /// partially fillable order needs a balance its legs scale to without
    /// hitting zero and carries it to the driver: a buy of 10 for 1000 needs
    /// 100, the price of one buy atom. The orders share one receivable buy
    /// token account, answered first — the pending sponsored order's is the
    /// same entry — and the sell and buy mints come last. An account
    /// approving another delegate, or owned by someone other than the order's
    /// owner, funds nothing.
    #[tokio::test]
    async fn drops_created_orders_their_sell_account_cannot_fund() {
        let sell = |amount, approved| {
            crate::tests::sell_token_account_json(
                [0x22; 32],
                [0x33; 32],
                amount,
                approved,
                crate::tests::STATE_PDA,
            )
        };
        let mut token_2022 = sell(1_000, Some(1_000));
        token_2022["owner"] = spl_token_2022_interface::ID.to_string().into();
        let other_mint = crate::tests::sell_token_account_json(
            [0x22; 32],
            [0x99; 32],
            1_000,
            Some(1_000),
            crate::tests::STATE_PDA,
        );
        let other_delegate = crate::tests::sell_token_account_json(
            [0x22; 32],
            [0x33; 32],
            1_000,
            Some(1_000),
            [0xBA; 32],
        );
        let other_owner = crate::tests::sell_token_account_json(
            [0xBB; 32],
            [0x33; 32],
            1_000,
            Some(1_000),
            crate::tests::STATE_PDA,
        );
        let response = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [
                crate::tests::token_account_json([0x44; 32]),
                sell(1_000, Some(1_000)),
                sell(999, Some(1_000)),
                sell(1_000, Some(999)),
                sell(1_000, None),
                other_mint,
                null,
                sell(0, Some(1_000)),
                sell(999, Some(999)),
                token_2022,
                sell(600, Some(600)),
                sell(99, Some(99)),
                sell(100, Some(100)),
                other_delegate,
                other_owner,
                crate::tests::mint_account_json(6),
                crate::tests::mint_account_json(6),
            ],
        });
        let provider = provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]));
        let selling = |account: u8, created_on_chain| Order {
            uid: IntentHash([account; 32]),
            sell_token_account: ChainPubkey([account; 32]),
            ..order([0x01; 32], created_on_chain)
        };
        let partial = |account| Order {
            partially_fillable: true,
            ..selling(account, true)
        };
        let orders = vec![
            selling(0x50, true),
            selling(0x51, true),
            selling(0x52, true),
            selling(0x53, true),
            selling(0x54, true),
            selling(0x55, true),
            partial(0x56),
            partial(0x57),
            selling(0x58, false),
            selling(0x59, true),
            Order {
                executed: 400,
                ..partial(0x5a)
            },
            Order {
                kind: OrderKind::Buy,
                buy_amount: 10,
                ..partial(0x5b)
            },
            Order {
                kind: OrderKind::Buy,
                buy_amount: 10,
                ..partial(0x5c)
            },
            selling(0x5d, true),
            selling(0x5e, true),
        ];
        let CheckedOrders {
            orders: kept,
            unsettleable,
            unreceivable,
            unfunded,
            ..
        } = provider.checked_orders(orders).await;
        let kept: Vec<(IntentHash, Option<u64>)> = kept
            .iter()
            .map(|order| (order.uid, order.sell_balance))
            .collect();
        assert_eq!(
            kept,
            [
                (IntentHash([0x50; 32]), Some(1_000)),
                (IntentHash([0x57; 32]), Some(999)),
                (IntentHash([0x58; 32]), None),
                (IntentHash([0x59; 32]), Some(1_000)),
                (IntentHash([0x5a; 32]), Some(600)),
                (IntentHash([0x5c; 32]), Some(100)),
            ]
        );
        assert!(unsettleable.is_empty());
        assert!(unreceivable.is_empty());
        assert_eq!(
            unfunded,
            (0x51..=0x56)
                .chain([0x5b, 0x5d, 0x5e])
                .map(|byte| IntentHash([byte; 32]))
                .collect::<Vec<_>>()
        );
    }

    /// A settlement-owned order sells a buffer the state PDA owns, which has
    /// no delegate: its held amount funds it. The same buffer funds nothing
    /// for an order of anyone else. The orders share one receivable buy token
    /// account, answered first, and the sell and buy mints come last.
    #[tokio::test]
    async fn funds_settlement_owned_orders_from_the_buffer() {
        let buffer = |amount| {
            crate::tests::sell_token_account_json(
                crate::tests::STATE_PDA,
                [0x33; 32],
                amount,
                None,
                crate::tests::STATE_PDA,
            )
        };
        let response = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [
                crate::tests::token_account_json([0x44; 32]),
                buffer(1_000),
                buffer(999),
                buffer(1_000),
                crate::tests::mint_account_json(6),
                crate::tests::mint_account_json(6),
            ],
        });
        let provider = provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]));
        let selling = |account: u8, owner| Order {
            uid: IntentHash([account; 32]),
            owner: ChainPubkey(owner),
            sell_token_account: ChainPubkey([account; 32]),
            ..order([0x01; 32], true)
        };
        let orders = vec![
            selling(0x60, crate::tests::STATE_PDA),
            selling(0x61, crate::tests::STATE_PDA),
            selling(0x62, [0x22; 32]),
        ];
        let CheckedOrders {
            orders: kept,
            unfunded,
            ..
        } = provider.checked_orders(orders).await;
        let kept: Vec<(IntentHash, Option<u64>)> = kept
            .iter()
            .map(|order| (order.uid, order.sell_balance))
            .collect();
        assert_eq!(kept, [(IntentHash([0x60; 32]), Some(1_000))]);
        assert_eq!(unfunded, [IntentHash([0x61; 32]), IntentHash([0x62; 32])]);
    }

    #[tokio::test]
    async fn falls_back_to_the_last_block_height() {
        let mut provider = provider(Mocks::from([(
            RpcRequest::GetBlockHeight,
            serde_json::json!(100),
        )]));
        assert_eq!(provider.block_height().await, Some(100));
        provider.rpc = SolanaRPC::new_mock_with_mocks(Mocks::from([(
            RpcRequest::GetBlockHeight,
            serde_json::json!("not a height"),
        )]));
        assert_eq!(provider.block_height().await, Some(100));
    }

    /// Orders on a mint the program cannot move stay out, on either side of
    /// the trade. A mint missing from the lookup counts as one the program
    /// cannot move. A later cut reuses the cached verdicts: its mock answers
    /// only the buy token accounts, so reading the mints again would judge
    /// them all missing.
    #[tokio::test]
    async fn drops_orders_on_mints_the_program_cannot_move() {
        let locked_mint = token_2022_mint(&[ExtensionType::NonTransferable], |mint| {
            mint.init_extension::<NonTransferable>(true).unwrap();
        });
        // The lookup reads the buy token accounts, each holding its order's
        // buy mint, then the mints in first-seen order: 0x33, 0x44, 0x88,
        // 0x99.
        let buy_accounts = [
            crate::tests::token_account_json([0x44; 32]),
            crate::tests::token_account_json([0x44; 32]),
            crate::tests::token_account_json([0x88; 32]),
            crate::tests::token_account_json([0x44; 32]),
        ];
        let response = serde_json::json!({
            "context": {"slot": 1u64, "apiVersion": "2.0.0"},
            "value": [
                buy_accounts[0],
                buy_accounts[1],
                buy_accounts[2],
                buy_accounts[3],
                crate::tests::mint_account_json(6),
                crate::tests::mint_account_json(6),
                account_json(&locked_mint),
                null,
            ],
        });
        let mut provider = provider(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]));
        let orders = vec![
            order([0x01; 32], false),
            Order {
                sell_token: ChainPubkey([0x88; 32]),
                ..order([0x02; 32], false)
            },
            Order {
                buy_token: ChainPubkey([0x88; 32]),
                ..order([0x03; 32], false)
            },
            Order {
                sell_token: ChainPubkey([0x99; 32]),
                ..order([0x04; 32], false)
            },
        ];
        let uids = |orders: &[Order]| orders.iter().map(|order| order.uid).collect::<Vec<_>>();

        let CheckedOrders {
            orders: kept,
            unsettleable,
            ..
        } = provider.checked_orders(orders.clone()).await;
        assert_eq!(uids(&kept), [IntentHash([0x01; 32])]);
        assert_eq!(
            unsettleable,
            [
                IntentHash([0x02; 32]),
                IntentHash([0x03; 32]),
                IntentHash([0x04; 32])
            ]
        );
        provider.rpc = SolanaRPC::new_mock_with_mocks(Mocks::from([(
            RpcRequest::GetMultipleAccounts,
            serde_json::json!({
                "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                "value": buy_accounts,
            }),
        )]));
        let kept = provider.checked_orders(orders).await.orders;
        assert_eq!(uids(&kept), [IntentHash([0x01; 32])]);
    }

    /// The watermark trips past the allowed lag, on a never-written indexer,
    /// and on a nonsensical negative slot.
    #[test]
    fn detects_indexer_lag() {
        assert!(!indexer_lags(100, Some(100), 10));
        assert!(!indexer_lags(100, Some(90), 10));
        assert!(indexer_lags(100, Some(89), 10));
        assert!(!indexer_lags(89, Some(100), 10));
        assert!(indexer_lags(100, None, 10));
        assert!(indexer_lags(100, Some(-1), 10));
    }
}
