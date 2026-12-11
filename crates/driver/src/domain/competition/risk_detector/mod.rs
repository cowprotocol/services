//! This module implements logic to detect risky orders that
//! a solver is not able to support. The module supports
//! flagging individual tokens that are not supported outright.
//! A bad token could for example be one that forbids trading
//! with AMMs, only allows 1 transfer per transaction/block, or
//! was simply built with a buggy compiler which makes it incompatible
//! with the settlement contract (see <https://github.com/cowprotocol/services/pull/781>).
//!
//! Additionally there are some heuristics to detect when an
//! order itself is somehow broken or causes issues and slipped through
//! other detection mechanisms. One big error case is orders adjusting
//! debt postions in lending protocols. While pre-checks might correctly
//! detect that the EIP 1271 signature is valid the transfer of the token
//! would fail because the user's debt position is not collateralized enough.
//! In other words the bad order detection is a last fail safe in case
//! we were not able to predict issues with orders and pre-emptively
//! filter them out of the auction.
use {
    crate::domain::competition::{Auction, order::Uid},
    eth_domain_types as eth,
    std::{
        collections::{HashMap, HashSet},
        fmt,
        time::Instant,
    },
};

pub mod bad_orders;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Quality {
    /// Solver is likely to produce working solutions when computing
    /// routes for this token.
    Supported,
    /// Solver will likely produce failing solutions when computing
    /// routes for this token. This can have many reasons:
    /// * fees on transfer
    /// * token enforces max transfer amount
    /// * trader is deny listed
    /// * bugs in the solidity compiler make it incompatible with the settlement
    ///   contract - see <https://github.com/cowprotocol/services/pull/781>
    /// * probably tons of other reasons
    Unsupported,
    /// The detection strategy does not have enough data to make an informed
    /// decision.
    Unknown,
}

#[derive(Default)]
pub struct Detector {
    /// manually configured list of supported and unsupported tokens. Only
    /// tokens that get detected incorrectly by the automatic detectors get
    /// listed here and therefore have a higher precedence.
    hardcoded: HashMap<eth::TokenAddress, Quality>,
    metrics: Option<bad_orders::metrics::Detector>,
}

impl Detector {
    /// Hardcodes tokens as (un)supported based on the provided config. This has
    /// the highest priority when looking up a token's quality.
    pub fn new(config: HashMap<eth::TokenAddress, Quality>) -> Self {
        Self {
            hardcoded: config,
            ..Default::default()
        }
    }

    /// Enables detection of unsupported tokens based on heuristics.
    pub fn with_metrics_detector(&mut self, detector: bad_orders::metrics::Detector) -> &mut Self {
        self.metrics = Some(detector);
        self
    }

    /// Returns the UIDs of all unsupported orders in the auction.
    pub fn unsupported_orders(&self, auction: &Auction) -> HashSet<Uid> {
        let now = Instant::now();
        let mut unsupported = HashSet::new();
        let mut removed_uids = Vec::new();

        for order in &auction.orders {
            if self
                .metrics
                .as_ref()
                .is_some_and(|metrics| metrics.get_quality(&order.uid, now) == Quality::Unsupported)
            {
                unsupported.insert(order.uid);
                continue;
            }

            let sell = self.get_token_quality(order.sell.token);
            let buy = self.get_token_quality(order.buy.token);
            if matches!(
                (sell, buy),
                (Quality::Unsupported, _) | (_, Quality::Unsupported)
            ) {
                unsupported.insert(order.uid);
                removed_uids.push(order.uid);
            }
        }

        if !removed_uids.is_empty() && !auction.is_quote() {
            tracing::debug!(orders = ?removed_uids, "ignored orders with unsupported tokens");
        }

        unsupported
    }

    /// Removes all unsupported orders from the auction.
    pub async fn filter_unsupported_orders_in_auction(&self, mut auction: Auction) -> Auction {
        let unsupported = self.unsupported_orders(&auction);
        if !unsupported.is_empty() {
            auction
                .orders
                .retain(|order| !unsupported.contains(&order.uid));
        }
        auction
    }

    /// Updates the tokens quality metric for successful operation.
    pub fn encoding_succeeded(&self, orders: &[Uid]) {
        if let Some(metrics) = &self.metrics {
            metrics.update_orders(orders, false);
        }
    }

    /// Updates the tokens quality metric for failures.
    pub fn encoding_failed(&self, orders: &[Uid]) {
        if let Some(metrics) = &self.metrics {
            metrics.update_orders(orders, true);
        }
    }

    fn get_token_quality(&self, token: eth::TokenAddress) -> Quality {
        let Some(quality) = self.hardcoded.get(&token) else {
            return Quality::Unknown;
        };
        *quality
    }
}

impl fmt::Debug for Detector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Detector")
            .field("hardcoded", &self.hardcoded)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            domain::competition::{
                Order,
                auction::{self, Tokens},
                order::{
                    BuyTokenBalance, OrderData, Partial, SellTokenBalance, Side, Signature,
                    signature,
                },
            },
            infra::solver,
            util,
        },
        eth_domain_types as eth,
        std::{collections::HashSet, sync::Arc, time::Duration},
    };

    fn token_address(byte: u8) -> eth::TokenAddress {
        eth::Address::from([byte; 20]).into()
    }

    fn order_uid(byte: u8) -> Uid {
        Uid::from_parts(Default::default(), eth::Address::from([byte; 20]), u32::MAX)
    }

    fn make_order(uid: Uid, sell_token: eth::TokenAddress, buy_token: eth::TokenAddress) -> Order {
        Order {
            data: Arc::new(OrderData {
                uid,
                receiver: Default::default(),
                created: util::Timestamp(0),
                valid_to: util::Timestamp(u32::MAX),
                buy: eth::Asset {
                    token: buy_token,
                    amount: eth::U256::from(100).into(),
                },
                sell: eth::Asset {
                    token: sell_token,
                    amount: eth::U256::from(100).into(),
                },
                side: Side::Sell,
                pre_interactions: Default::default(),
                post_interactions: Default::default(),
                sell_token_balance: SellTokenBalance::Erc20,
                buy_token_balance: BuyTokenBalance::Erc20,
                signature: Signature {
                    scheme: signature::Scheme::PreSign,
                    data: Default::default(),
                    signer: Default::default(),
                },
                protocol_fees: Default::default(),
                quote: Default::default(),
                penalty_cap_native: Default::default(),
            }),
            app_data: Default::default(),
            partial: Partial::No,
        }
    }

    fn make_auction(orders: Vec<Order>) -> Auction {
        Auction {
            id: auction::Kind::Competition(auction::Id(1)),
            orders,
            tokens: Arc::new(Tokens::default()),
            gas_price: eth::GasPrice::new(eth::U256::from(1).into(), eth::U256::from(1).into(), 1),
            deadline: Default::default(),
            surplus_capturing_jit_order_owners: Arc::new(HashSet::new()),
        }
    }

    #[tokio::test]
    async fn unsupported_orders_returns_uids_for_bad_tokens_and_bad_orders() {
        let supported = token_address(1);
        let unknown = token_address(2);
        let unsupported_sell = token_address(3);
        let unsupported_buy = token_address(4);

        let mut detector = Detector::new(HashMap::from([
            (supported, Quality::Supported),
            (unsupported_sell, Quality::Unsupported),
            (unsupported_buy, Quality::Unsupported),
        ]));
        let metrics = bad_orders::metrics::Detector::new(
            0.5,
            2,
            false,
            Duration::from_secs(60),
            Duration::from_hours(1),
            Duration::from_hours(1),
            solver::Name("test-solver".to_string()),
        );
        let bad_metrics_uid = order_uid(10);
        metrics.update_orders(&[bad_metrics_uid], true);
        metrics.update_orders(&[bad_metrics_uid], true);
        detector.with_metrics_detector(metrics);

        let keep_1 = make_order(order_uid(1), supported, unknown);
        let bad_sell = make_order(order_uid(2), unsupported_sell, supported);
        let bad_buy = make_order(order_uid(3), supported, unsupported_buy);
        let bad_metrics = make_order(bad_metrics_uid, supported, unknown);
        let keep_2 = make_order(order_uid(4), unknown, supported);

        let auction = make_auction(vec![keep_1, bad_sell, bad_buy, bad_metrics, keep_2]);

        let unsupported = detector.unsupported_orders(&auction);
        assert_eq!(
            unsupported,
            HashSet::from([order_uid(2), order_uid(3), bad_metrics_uid])
        );
        assert_eq!(auction.orders.len(), 5);
    }

    #[tokio::test]
    async fn filter_unsupported_orders_in_auction_preserves_order() {
        let supported = token_address(1);
        let unsupported = token_address(2);
        let detector = Detector::new(HashMap::from([
            (supported, Quality::Supported),
            (unsupported, Quality::Unsupported),
        ]));

        let auction = make_auction(vec![
            make_order(order_uid(1), supported, supported),
            make_order(order_uid(2), unsupported, supported),
            make_order(order_uid(3), supported, supported),
            make_order(order_uid(4), supported, unsupported),
            make_order(order_uid(5), supported, supported),
        ]);

        let filtered = detector.filter_unsupported_orders_in_auction(auction).await;
        let remaining: Vec<_> = filtered.orders.iter().map(|o| o.uid).collect();
        assert_eq!(remaining, vec![order_uid(1), order_uid(3), order_uid(5)]);
    }
}
