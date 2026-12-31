//! Which fee policies an order is charged: the protocol's and its partners'.

use {
    crate::domain::auction::{Order, OrderKind},
    app_data::solana::ProtocolAppData,
    chain_types::solana::{Pubkey, Solana},
    chrono::{DateTime, Utc},
    configs::autopilot::fee_policy::{
        FeePoliciesConfig,
        FeePolicy as PolicyConfig,
        FeePolicyKind,
        FeePolicyOrderClass,
    },
    fee_engine::{Fee, FeeFactor, PartnerFee},
    protocol_fees::Side,
};

/// A fee policy as the driver applies it to a fill.
pub type FeePolicy = protocol_fees::FeePolicy<Solana>;

/// A fee policy together with the party it is charged for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PolicyWithOrigin {
    pub policy: FeePolicy,
    pub origin: Origin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Configured by the protocol.
    Protocol,
    /// Requested by a partner via the order's app data.
    Partner,
}

/// The quote an order was placed against. The quote's execution cost is
/// netted into its amounts, so `fee` is zero.
pub type Quote = protocol_fees::Quote<Solana>;

/// The configured fee policies, the EVM autopilot's `[fee-policies]`
/// section. A protocol policy applies by the order's class: market when the
/// linked quote meets the order's limit, limit otherwise.
#[derive(Clone, Debug, Default)]
pub struct ProtocolFees {
    config: FeePoliciesConfig,
    /// The share of an order's volume that its partner fees may take
    /// together. `None` charges no partner fee.
    max_partner_fee: Option<FeeFactor>,
}

impl ProtocolFees {
    pub fn new(config: FeePoliciesConfig) -> Self {
        let max_partner_fee = config
            .max_partner_fee
            .map(|cap| FeeFactor::try_from(cap.get()).expect("a config factor is in [0, 1)"));
        Self {
            config,
            max_partner_fee,
        }
    }

    /// The fee policies of `order` at `now`, in application order: the volume
    /// fees, then the surplus and price improvement fees, each group with the
    /// protocol's fees first. The partner fees are the ones its app data asks
    /// for, capped together at `max-partner-fee`. All price improvement fees
    /// share one reference, the order's quote after the volume fees.
    pub fn policies(&self, order: &Order, now: DateTime<Utc>) -> Vec<PolicyWithOrigin> {
        let quote = reference_quote(order.sell_amount, order.quote);
        let protocol = self
            .protocol_policies(order, now)
            .into_iter()
            .map(|policy| PolicyWithOrigin {
                policy,
                origin: Origin::Protocol,
            });
        let partner = self
            .max_partner_fee
            .map(|cap| fee_engine::partner_fees(&partner_fees(&order.protocol_app_data), cap))
            .unwrap_or_default()
            .into_iter()
            .map(|fee| PolicyWithOrigin {
                policy: policy(fee, quote),
                origin: Origin::Partner,
            });
        let mut policies: Vec<_> = protocol.chain(partner).collect();
        // The accounting finds the recipient of a partner fee by its position
        // among the partner fees of its kind, so the sort has to be stable.
        policies.sort_by_key(|fee| volume_factor(&fee.policy).is_none());
        let side = match order.kind {
            OrderKind::Sell => Side::Sell,
            OrderKind::Buy => Side::Buy,
        };
        let reference =
            quote.after_volume_fees(side, policies.iter().map(|fee| volume_factor(&fee.policy)));
        for fee in &mut policies {
            if let FeePolicy::PriceImprovement { quote, .. } = &mut fee.policy {
                *quote = reference;
            }
        }
        policies
    }

    /// The protocol's policies that apply to `order` at `now`, in config
    /// order. A price improvement policy carries the order's quote before any
    /// volume fee.
    fn protocol_policies(&self, order: &Order, now: DateTime<Utc>) -> Vec<FeePolicy> {
        let quote = reference_quote(order.sell_amount, order.quote);
        let in_market = in_market(order, &quote);
        self.policies_at(now)
            .iter()
            .filter(|policy| match policy.order_class {
                FeePolicyOrderClass::Any => true,
                FeePolicyOrderClass::Market => in_market,
                FeePolicyOrderClass::Limit => !in_market,
            })
            .map(|policy| match &policy.kind {
                FeePolicyKind::Surplus {
                    factor,
                    max_volume_factor,
                } => FeePolicy::Surplus {
                    factor: factor.get(),
                    max_volume_factor: max_volume_factor.get(),
                },
                FeePolicyKind::PriceImprovement {
                    factor,
                    max_volume_factor,
                } => FeePolicy::PriceImprovement {
                    factor: factor.get(),
                    max_volume_factor: max_volume_factor.get(),
                    quote,
                },
                FeePolicyKind::Volume { factor } => FeePolicy::Volume {
                    factor: factor.get(),
                },
            })
            .collect()
    }

    /// The upcoming policies once their timestamp has passed, the current
    /// ones until then. An empty upcoming list never takes over, like on EVM.
    fn policies_at(&self, now: DateTime<Utc>) -> &[PolicyConfig] {
        let upcoming = &self.config.upcoming_policies;
        match upcoming.effective_from_timestamp {
            Some(effective) if effective <= now && !upcoming.policies.is_empty() => {
                &upcoming.policies
            }
            _ => &self.config.policies,
        }
    }
}

/// The partner fees of the app data, for the engine to cap.
fn partner_fees(protocol: &ProtocolAppData) -> Vec<PartnerFee> {
    protocol
        .partner_fee
        .iter()
        .map(|fee| match fee.policy {
            app_data::FeePolicy::Volume { bps } => PartnerFee::Volume { bps },
            app_data::FeePolicy::Surplus {
                bps,
                max_volume_bps,
            } => PartnerFee::Surplus {
                bps,
                max_volume_bps,
            },
            app_data::FeePolicy::PriceImprovement {
                bps,
                max_volume_bps,
            } => PartnerFee::PriceImprovement {
                bps,
                max_volume_bps,
            },
        })
        .collect()
}

fn volume_factor(policy: &FeePolicy) -> Option<f64> {
    match policy {
        FeePolicy::Volume { factor } => Some(*factor),
        FeePolicy::Surplus { .. } | FeePolicy::PriceImprovement { .. } => None,
    }
}

/// A capped partner fee as a policy. A price improvement fee measures the
/// fill against `quote`.
fn policy(fee: Fee, quote: Quote) -> FeePolicy {
    match fee {
        Fee::Volume { factor } => FeePolicy::Volume {
            factor: factor.to_f64(),
        },
        Fee::Surplus {
            factor,
            max_volume_factor,
        } => FeePolicy::Surplus {
            factor: factor.to_f64(),
            max_volume_factor: max_volume_factor.to_f64(),
        },
        Fee::PriceImprovement {
            factor,
            max_volume_factor,
        } => FeePolicy::PriceImprovement {
            factor: factor.to_f64(),
            max_volume_factor: max_volume_factor.to_f64(),
            quote,
        },
    }
}

/// The quote an order selling `sell_amount` is classed and measured against:
/// its linked quote, or without one the zero-buy reference quote, as on EVM,
/// which puts the order out of market.
pub fn reference_quote(sell_amount: u64, linked: Option<Quote>) -> Quote {
    linked.unwrap_or(Quote {
        sell_amount,
        buy_amount: 0,
        fee: 0,
        solver: Pubkey([0; 32]),
    })
}

/// Whether the order's limit sits within its quote: the quote buys at least
/// the limit's rate. The EVM `is_order_outside_market_price` check with the
/// quote's fee at zero, exact in `u128`.
fn in_market(order: &Order, quote: &Quote) -> bool {
    u128::from(order.sell_amount) * u128::from(quote.buy_amount)
        >= u128::from(quote.sell_amount) * u128::from(order.buy_amount)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        chain_types::solana::{AppData, IntentHash},
    };

    fn order(kind: OrderKind, quote: Option<Quote>) -> Order {
        Order {
            uid: IntentHash([1; 32]),
            owner: Pubkey([2; 32]),
            receiver: None,
            sell_token: Pubkey([3; 32]),
            buy_token: Pubkey([4; 32]),
            sell_token_account: Pubkey([5; 32]),
            buy_token_account: Pubkey([6; 32]),
            sell_amount: 1_000,
            buy_amount: 2_000,
            valid_to: 42,
            kind,
            partially_fillable: false,
            order_pda: Pubkey([7; 32]),
            app_data: AppData([0; 32]),
            created_on_chain: true,
            executed: 0,
            creation: None,
            sell_balance: None,
            quote,
            protocol_fees: Vec::new(),
            protocol_app_data: Default::default(),
            penalty_cap: None,
        }
    }

    /// An unlinked sell order whose app data asks for `partner_fees`.
    fn asking(partner_fees: &[app_data::FeePolicy]) -> Order {
        let partner_fee = partner_fees
            .iter()
            .cloned()
            .map(|policy| app_data::PartnerFee {
                policy,
                recipient: Default::default(),
            })
            .collect();
        Order {
            protocol_app_data: ProtocolAppData { partner_fee },
            ..order(OrderKind::Sell, None)
        }
    }

    fn partner(policy: FeePolicy) -> PolicyWithOrigin {
        PolicyWithOrigin {
            policy,
            origin: Origin::Partner,
        }
    }

    fn quote(sell_amount: u64, buy_amount: u64) -> Quote {
        Quote {
            sell_amount,
            buy_amount,
            fee: 0,
            solver: Pubkey([9; 32]),
        }
    }

    fn from_toml(toml: &str) -> ProtocolFees {
        ProtocolFees::new(toml::from_str(toml).unwrap())
    }

    const BY_CLASS: &str = r#"
        [[policies]]
        kind.surplus = { factor = 0.5, max-volume-factor = 0.9 }
        order-class = "limit"

        [[policies]]
        kind.price-improvement = { factor = 0.3, max-volume-factor = 0.01 }
        order-class = "market"

        [[policies]]
        kind.volume = { factor = 0.001 }
        order-class = "any"
    "#;

    /// Selling 1000 for 2000: a quote buying 2000 or more for 1000 puts the
    /// order in market, one buying less, or none, makes it a limit order.
    /// The policies keep the config order and a price improvement policy
    /// carries the linked quote.
    #[test]
    fn a_policy_applies_by_the_orders_class() {
        let fees = from_toml(BY_CLASS);
        let now = Utc::now();
        let market =
            fees.protocol_policies(&order(OrderKind::Sell, Some(quote(1_000, 2_000))), now);
        assert_eq!(
            market,
            vec![
                FeePolicy::PriceImprovement {
                    factor: 0.3,
                    max_volume_factor: 0.01,
                    quote: quote(1_000, 2_000),
                },
                FeePolicy::Volume { factor: 0.001 },
            ]
        );
        let limit = vec![
            FeePolicy::Surplus {
                factor: 0.5,
                max_volume_factor: 0.9,
            },
            FeePolicy::Volume { factor: 0.001 },
        ];
        assert_eq!(
            fees.protocol_policies(&order(OrderKind::Sell, Some(quote(1_000, 1_999))), now),
            limit
        );
        assert_eq!(
            fees.protocol_policies(&order(OrderKind::Sell, None), now),
            limit
        );
        // A buy order compares the same rate.
        assert!(matches!(
            fees.protocol_policies(&order(OrderKind::Buy, Some(quote(999, 2_000))), now)[..],
            [FeePolicy::PriceImprovement { quote: linked, .. }, FeePolicy::Volume { .. }]
                if linked == quote(999, 2_000)
        ));
        assert_eq!(
            fees.protocol_policies(&order(OrderKind::Buy, Some(quote(1_001, 2_000))), now),
            limit
        );
    }

    /// A price improvement policy on an order without a linked quote gets
    /// the zero-buy reference quote, like on EVM.
    #[test]
    fn an_unlinked_order_gets_the_zero_buy_reference_quote() {
        let fees = from_toml(
            r#"
            [[policies]]
            kind.price-improvement = { factor = 0.3, max-volume-factor = 0.01 }
            order-class = "any"
            "#,
        );
        assert_eq!(
            fees.protocol_policies(&order(OrderKind::Sell, None), Utc::now()),
            vec![FeePolicy::PriceImprovement {
                factor: 0.3,
                max_volume_factor: 0.01,
                quote: Quote {
                    sell_amount: 1_000,
                    buy_amount: 0,
                    fee: 0,
                    solver: Pubkey([0; 32]),
                },
            }]
        );
    }

    #[test]
    fn upcoming_policies_take_over_at_their_timestamp() {
        let fees = from_toml(
            r#"
            [[policies]]
            kind.volume = { factor = 0.001 }
            order-class = "any"

            [upcoming-policies]
            effective-from-timestamp = "2026-01-01T00:00:00Z"

            [[upcoming-policies.policies]]
            kind.volume = { factor = 0.002 }
            order-class = "any"
            "#,
        );
        let order = order(OrderKind::Sell, None);
        let at = |timestamp: &str| fees.protocol_policies(&order, timestamp.parse().unwrap());
        assert_eq!(
            at("2025-12-31T23:59:59Z"),
            vec![FeePolicy::Volume { factor: 0.001 }]
        );
        assert_eq!(
            at("2026-01-01T00:00:00Z"),
            vec![FeePolicy::Volume { factor: 0.002 }]
        );

        let empty_upcoming = from_toml(
            r#"
            [[policies]]
            kind.volume = { factor = 0.001 }
            order-class = "any"

            [upcoming-policies]
            effective-from-timestamp = "2026-01-01T00:00:00Z"
            "#,
        );
        assert_eq!(
            empty_upcoming.protocol_policies(&order, "2026-06-01T00:00:00Z".parse().unwrap()),
            vec![FeePolicy::Volume { factor: 0.001 }]
        );
    }

    #[test]
    fn no_config_means_no_policies() {
        assert!(
            ProtocolFees::default()
                .protocol_policies(&order(OrderKind::Sell, Some(quote(1, 1))), Utc::now())
                .is_empty()
        );
    }

    /// Under a 1% cap the asks of 0.6% and 0.3% both fit: the first leaves
    /// `1.01 / 1.006 - 1`, about 0.4%.
    #[test]
    fn partner_fees_follow_the_protocol_fees() {
        let fees = from_toml(
            r#"
            max-partner-fee = 0.01

            [[policies]]
            kind.volume = { factor = 0.001 }
            order-class = "any"
            "#,
        );
        let order = asking(&[
            app_data::FeePolicy::Volume { bps: 60 },
            app_data::FeePolicy::Surplus {
                bps: 5_000,
                max_volume_bps: 30,
            },
        ]);
        assert_eq!(
            fees.policies(&order, Utc::now()),
            vec![
                PolicyWithOrigin {
                    policy: FeePolicy::Volume { factor: 0.001 },
                    origin: Origin::Protocol,
                },
                partner(FeePolicy::Volume { factor: 0.006 }),
                partner(FeePolicy::Surplus {
                    factor: 0.5,
                    max_volume_factor: 0.003,
                }),
            ]
        );
    }

    /// A fee past the cap stays, with a zero share, as on EVM.
    #[test]
    fn partner_fees_share_the_cap() {
        let fees = from_toml("max-partner-fee = 0.01");
        let order = asking(&[
            app_data::FeePolicy::Volume { bps: 200 },
            app_data::FeePolicy::Volume { bps: 50 },
        ]);
        assert_eq!(
            fees.policies(&order, Utc::now()),
            vec![
                partner(FeePolicy::Volume { factor: 0.01 }),
                partner(FeePolicy::Volume { factor: 0.0 }),
            ]
        );
    }

    /// The driver refuses a whole auction over one factor outside `[0, 1)`.
    #[test]
    fn no_ask_leaves_the_factor_range() {
        let fees = from_toml("max-partner-fee = 0.99");
        let order = asking(&[
            app_data::FeePolicy::Surplus {
                bps: u64::MAX,
                max_volume_bps: u64::MAX,
            },
            app_data::FeePolicy::PriceImprovement {
                bps: 10_000,
                max_volume_bps: 10_000,
            },
            app_data::FeePolicy::Volume { bps: u64::MAX },
        ]);
        let policies = fees.policies(&order, Utc::now());
        assert_eq!(policies.len(), 3);
        for PolicyWithOrigin { policy, .. } in policies {
            let factors = match policy {
                FeePolicy::Volume { factor } => vec![factor],
                FeePolicy::Surplus {
                    factor,
                    max_volume_factor,
                }
                | FeePolicy::PriceImprovement {
                    factor,
                    max_volume_factor,
                    ..
                } => vec![factor, max_volume_factor],
            };
            assert!(
                factors.iter().all(|factor| (0.0..1.0).contains(factor)),
                "{policy:?}"
            );
        }
    }

    #[test]
    fn without_a_cap_no_partner_fee_is_charged() {
        let order = asking(&[app_data::FeePolicy::Volume { bps: 60 }]);
        let now = Utc::now();
        assert!(ProtocolFees::default().policies(&order, now).is_empty());
        let fees = from_toml(
            r#"
            [[policies]]
            kind.volume = { factor = 0.001 }
            order-class = "any"
            "#,
        );
        assert_eq!(
            fees.policies(&order, now),
            vec![PolicyWithOrigin {
                policy: FeePolicy::Volume { factor: 0.001 },
                origin: Origin::Protocol,
            }]
        );
    }

    /// Like a protocol one: the linked quote, or the zero-buy reference.
    #[test]
    fn a_partner_price_improvement_fee_carries_the_orders_quote() {
        let fees = from_toml("max-partner-fee = 0.01");
        let ask = app_data::FeePolicy::PriceImprovement {
            bps: 2_000,
            max_volume_bps: 40,
        };
        let charged = |quote| {
            vec![partner(FeePolicy::PriceImprovement {
                factor: 0.2,
                max_volume_factor: 0.004,
                quote,
            })]
        };
        let linked = Order {
            quote: Some(quote(1_000, 2_000)),
            ..asking(std::slice::from_ref(&ask))
        };
        let now = Utc::now();
        assert_eq!(fees.policies(&linked, now), charged(quote(1_000, 2_000)));
        assert_eq!(
            fees.policies(&asking(&[ask]), now),
            charged(reference_quote(1_000, None))
        );
    }

    /// Whatever the order in the config and in the app data, and with one
    /// reference for both price improvement fees: the quote less the 10% and
    /// 1% volume fees for a sell order, plus them for a buy order.
    #[test]
    fn volume_fees_apply_before_price_improvement_fees() {
        let fees = from_toml(
            r#"
            max-partner-fee = 0.05

            [[policies]]
            kind.price-improvement = { factor = 0.3, max-volume-factor = 0.01 }
            order-class = "any"

            [[policies]]
            kind.volume = { factor = 0.1 }
            order-class = "any"
            "#,
        );
        for (kind, reference) in [
            (OrderKind::Sell, quote(1_000, 1_782)),
            (OrderKind::Buy, quote(1_111, 2_000)),
        ] {
            let order = Order {
                kind,
                quote: Some(quote(1_000, 2_000)),
                ..asking(&[
                    app_data::FeePolicy::PriceImprovement {
                        bps: 5_000,
                        max_volume_bps: 40,
                    },
                    app_data::FeePolicy::Volume { bps: 100 },
                ])
            };
            assert_eq!(
                fees.policies(&order, Utc::now()),
                vec![
                    PolicyWithOrigin {
                        policy: FeePolicy::Volume { factor: 0.1 },
                        origin: Origin::Protocol,
                    },
                    partner(FeePolicy::Volume { factor: 0.01 }),
                    PolicyWithOrigin {
                        policy: FeePolicy::PriceImprovement {
                            factor: 0.3,
                            max_volume_factor: 0.01,
                            quote: reference,
                        },
                        origin: Origin::Protocol,
                    },
                    partner(FeePolicy::PriceImprovement {
                        factor: 0.5,
                        max_volume_factor: 0.004,
                        quote: reference,
                    }),
                ]
            );
        }
    }

    #[test]
    fn a_document_asks_for_its_partner_fees_in_order() {
        let recipient = solana_sdk::pubkey::Pubkey::new_unique();
        let document = format!(
            r#"{{"metadata":{{"partnerFee":[
                {{"bps":25,"recipient":"{recipient}"}},
                {{"volumeBps":10,"recipient":"{recipient}"}},
                {{"surplusBps":5000,"maxVolumeBps":30,"recipient":"{recipient}"}},
                {{"priceImprovementBps":2000,"maxVolumeBps":40,"recipient":"{recipient}"}}
            ]}}}}"#
        );
        assert_eq!(
            partner_fees(&app_data::solana::parse(document.as_bytes()).unwrap()),
            vec![
                PartnerFee::Volume { bps: 25 },
                PartnerFee::Volume { bps: 10 },
                PartnerFee::Surplus {
                    bps: 5_000,
                    max_volume_bps: 30,
                },
                PartnerFee::PriceImprovement {
                    bps: 2_000,
                    max_volume_bps: 40,
                },
            ]
        );
    }
}
