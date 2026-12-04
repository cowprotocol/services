//! Per-order penalty caps (CIP-87).

use {
    crate::{
        domain::auction::{Order, OrderKind},
        infra::config,
    },
    bigdecimal::ToPrimitive,
    chain_types::{
        Amount,
        ChainTypes,
        solana::{Pubkey, Solana},
    },
    configs::autopilot::penalty_cap::PenaltyFactor,
    std::{
        collections::{HashMap, HashSet},
        sync::atomic::{AtomicU64, Ordering},
    },
};

/// Computes per-order penalty caps (CIP-87): the most a solver can be
/// penalized for winning an order but failing to execute it, in lamports.
///
/// The cap is a fraction of the order's volume, bounded by a configured USD
/// amount. The fraction depends on whether the traded tokens belong to a
/// configured bucket (e.g. correlated tokens).
pub struct PenaltyCapCalculator {
    default_factor: PenaltyFactor,
    /// Token buckets with the factor of the orders trading within them.
    overrides: Vec<(HashSet<Pubkey>, PenaltyFactor)>,
    /// The USD bound in atoms of the reference token.
    absolute_cap_atoms: u64,
    usd_reference_token: Pubkey,
    wrapped_native: Pubkey,
    /// Latest native price of the USD reference token, scaled like auction
    /// prices.
    usd_reference_price: AtomicU64,
}

impl PenaltyCapCalculator {
    pub fn new(
        config: &config::PenaltyCap,
        wrapped_native: Pubkey,
        usd_reference_token_decimals: u8,
        initial_usd_reference_price: u64,
    ) -> Self {
        metrics()
            .usd_price_last_update
            .set(chrono::Utc::now().timestamp());
        Self {
            default_factor: config.default_factor,
            overrides: config
                .overrides
                .iter()
                .map(|bucket| {
                    let tokens = bucket.tokens.iter().map(|token| Pubkey(token.to_bytes()));
                    (tokens.collect(), bucket.factor)
                })
                .collect(),
            absolute_cap_atoms: (config.absolute_cap_usd
                * 10f64.powi(i32::from(usd_reference_token_decimals)))
            .round()
            .to_u64()
            .expect("penalty cap USD bound cannot be converted into reference token atoms"),
            usd_reference_token: Pubkey(config.usd_reference_token.to_bytes()),
            wrapped_native,
            usd_reference_price: AtomicU64::new(initial_usd_reference_price),
        }
    }

    pub fn usd_reference_token(&self) -> Pubkey {
        self.usd_reference_token
    }

    /// Must be called with every fresh price of the USD reference token: the
    /// last update metric is how a stale USD bound gets noticed.
    pub fn set_usd_price(&self, price: u64) {
        self.usd_reference_price.store(price, Ordering::Relaxed);
        metrics()
            .usd_price_last_update
            .set(chrono::Utc::now().timestamp());
    }

    /// The order's penalty cap in lamports.
    ///
    /// The order's volume is its signed sell amount for a sell order and its
    /// signed buy amount for a buy order, valued at the auction's native
    /// prices. Without a price for that token, or when the volume overflows,
    /// the USD bound applies.
    pub fn calculate(&self, order: &Order, prices: &HashMap<Pubkey, u64>) -> u64 {
        let (token, amount) = match order.kind {
            OrderKind::Sell => (order.sell_token, order.sell_amount),
            OrderKind::Buy => (order.buy_token, order.buy_amount),
        };
        let absolute_cap = self.absolute_cap();
        let factor = self.factor(order.sell_token, order.buy_token);
        prices
            .get(&token)
            .and_then(|&price| {
                amount
                    .try_widening_mul_div_floor(price, Solana::NATIVE_PRICE_DENOMINATOR)
                    .ok()
            })
            .map_or(absolute_cap, |volume| {
                factor.apply_to_u64(volume).min(absolute_cap)
            })
    }

    /// The USD bound in lamports at the latest price of the reference token.
    pub(crate) fn absolute_cap(&self) -> u64 {
        Solana::value_in_native(
            self.usd_reference_price.load(Ordering::Relaxed),
            self.absolute_cap_atoms,
        )
    }

    /// The first override holding both tokens wins.
    fn factor(&self, sell_token: Pubkey, buy_token: Pubkey) -> PenaltyFactor {
        // Only the buy side needs normalizing: an order can buy native SOL
        // but only ever sells the wrapped mint.
        let buy_token = Solana::canonical_token(buy_token, self.wrapped_native);
        self.overrides
            .iter()
            .find(|(tokens, _)| tokens.contains(&sell_token) && tokens.contains(&buy_token))
            .map_or(self.default_factor, |(_, factor)| *factor)
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "penalty_cap")]
struct Metrics {
    /// Unix timestamp (in seconds) of the last update of the USD reference
    /// token's native price.
    usd_price_last_update: prometheus::IntGauge,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        chain_types::solana::{AppData, IntentHash, NATIVE_SOL},
        proptest::prelude::*,
    };

    const WSOL: Pubkey = Pubkey([0xff; 32]);
    const USDC: Pubkey = Pubkey([0x01; 32]);
    const JITOSOL: Pubkey = Pubkey([0x02; 32]);
    const BONK: Pubkey = Pubkey([0x03; 32]);

    /// One atom is worth one lamport.
    const PAR: u64 = Solana::NATIVE_PRICE_DENOMINATOR;
    const SOL: u64 = 1_000_000_000;
    /// SOL at $200: one USDC atom is worth 5 lamports.
    const USDC_PRICE: u64 = 5 * PAR;
    /// The $20 bound at [`USDC_PRICE`].
    const BOUND: u64 = SOL / 10;

    fn sdk(token: Pubkey) -> solana_sdk::pubkey::Pubkey {
        solana_sdk::pubkey::Pubkey::new_from_array(token.0)
    }

    fn bucket(tokens: &[Pubkey], factor: f64) -> config::PenaltyCapOverride {
        config::PenaltyCapOverride {
            tokens: tokens.iter().copied().map(sdk).collect(),
            factor: factor.try_into().unwrap(),
        }
    }

    fn config() -> config::PenaltyCap {
        config::PenaltyCap {
            default_factor: 0.0004.try_into().unwrap(),
            absolute_cap_usd: 20.,
            usd_reference_token: sdk(USDC),
            overrides: vec![bucket(&[WSOL, JITOSOL], 0.00001)],
        }
    }

    fn calculator_from(config: &config::PenaltyCap) -> PenaltyCapCalculator {
        PenaltyCapCalculator::new(config, WSOL, 6, USDC_PRICE)
    }

    fn calculator() -> PenaltyCapCalculator {
        calculator_from(&config())
    }

    fn order(kind: OrderKind, sell: (Pubkey, u64), buy: (Pubkey, u64)) -> Order {
        Order {
            uid: IntentHash([1; 32]),
            owner: Pubkey([2; 32]),
            receiver: None,
            sell_token: sell.0,
            buy_token: buy.0,
            sell_token_account: Pubkey([5; 32]),
            buy_token_account: Pubkey([6; 32]),
            sell_amount: sell.1,
            buy_amount: buy.1,
            valid_to: 42,
            kind,
            partially_fillable: false,
            order_pda: Pubkey([7; 32]),
            app_data: AppData([0; 32]),
            created_on_chain: true,
            executed: 0,
            creation: None,
            sell_balance: None,
            quote: None,
            protocol_fees: Vec::new(),
            penalty_cap: None,
        }
    }

    fn bonk_sell(amount: u64) -> Order {
        order(OrderKind::Sell, (BONK, amount), (USDC, 1))
    }

    fn bonk_at(price: u64) -> HashMap<Pubkey, u64> {
        HashMap::from([(BONK, price)])
    }

    #[test]
    fn sell_order_uses_sell_amount() {
        // The buy token has no price, which must not matter for a sell.
        let order = order(OrderKind::Sell, (BONK, SOL), (USDC, 200_000_000));
        assert_eq!(calculator().calculate(&order, &bonk_at(PAR)), 400_000);
    }

    #[test]
    fn buy_order_uses_buy_amount() {
        // The sell token has no price, which must not matter for a buy.
        let order = order(OrderKind::Buy, (USDC, 400_000_000), (BONK, 2 * SOL));
        assert_eq!(calculator().calculate(&order, &bonk_at(PAR)), 800_000);
    }

    #[test]
    fn native_sol_buy_is_valued_at_its_own_price() {
        let order = order(OrderKind::Buy, (USDC, 200_000_000), (NATIVE_SOL, SOL));
        let prices = HashMap::from([(NATIVE_SOL, PAR)]);
        assert_eq!(calculator().calculate(&order, &prices), 400_000);
    }

    #[test]
    fn volume_follows_the_token_price() {
        // 200 USDC at 5 lamports per atom is 1 SOL of volume.
        let usdc = order(OrderKind::Sell, (USDC, 200_000_000), (BONK, 1));
        let prices = HashMap::from([(USDC, USDC_PRICE)]);
        assert_eq!(calculator().calculate(&usdc, &prices), 400_000);
    }

    #[test]
    fn volume_is_the_signed_amount_whatever_was_filled() {
        let filled = Order {
            partially_fillable: true,
            executed: SOL / 2,
            sell_balance: Some(1),
            ..bonk_sell(SOL)
        };
        assert_eq!(calculator().calculate(&filled, &bonk_at(PAR)), 400_000);
    }

    #[test]
    fn cap_rounds_down_to_whole_lamports() {
        // 4 bps reach one lamport at 2,500 lamports of volume.
        let calculator = calculator();
        assert_eq!(calculator.calculate(&bonk_sell(2_499), &bonk_at(PAR)), 0);
        assert_eq!(calculator.calculate(&bonk_sell(2_500), &bonk_at(PAR)), 1);
    }

    #[test]
    fn applies_bucket_override() {
        let order = order(OrderKind::Sell, (JITOSOL, SOL), (WSOL, SOL));
        let prices = HashMap::from([(JITOSOL, PAR)]);
        assert_eq!(calculator().calculate(&order, &prices), 10_000);
    }

    #[test]
    fn native_sol_buy_matches_the_wrapped_bucket() {
        let order = order(OrderKind::Sell, (JITOSOL, SOL), (NATIVE_SOL, SOL));
        let prices = HashMap::from([(JITOSOL, PAR)]);
        assert_eq!(calculator().calculate(&order, &prices), 10_000);
    }

    #[test]
    fn first_matching_override_wins() {
        let calculator = calculator_from(&config::PenaltyCap {
            overrides: vec![
                bucket(&[USDC, BONK], 0.0001),
                bucket(&[WSOL, JITOSOL], 0.00001),
                bucket(&[WSOL, JITOSOL, BONK], 0.0002),
            ],
            ..config()
        });
        let both = order(OrderKind::Sell, (JITOSOL, SOL), (WSOL, SOL));
        let prices = HashMap::from([(JITOSOL, PAR)]);
        assert_eq!(calculator.calculate(&both, &prices), 10_000);
        // Only the last bucket holds both tokens.
        let last = order(OrderKind::Sell, (BONK, SOL), (JITOSOL, 1));
        assert_eq!(calculator.calculate(&last, &bonk_at(PAR)), 200_000);
    }

    #[test]
    fn absolute_cap_binds_for_large_volumes() {
        // 4 bps of 1,000 SOL is 0.4 SOL, above the 0.1 SOL bound.
        assert_eq!(
            calculator().calculate(&bonk_sell(1_000 * SOL), &bonk_at(PAR)),
            BOUND
        );
    }

    #[test]
    fn absolute_cap_follows_the_usd_price() {
        let calculator = calculator();
        // SOL at $100 doubles the lamports the $20 bound is worth.
        calculator.set_usd_price(10 * PAR);
        assert_eq!(
            calculator.calculate(&bonk_sell(1_000 * SOL), &bonk_at(PAR)),
            2 * BOUND
        );
    }

    #[test]
    fn absolute_cap_scales_with_the_reference_token_decimals() {
        // One cent of a 9 decimal token is 10^7 atoms, 5 lamports each.
        let calculator = PenaltyCapCalculator::new(
            &config::PenaltyCap {
                absolute_cap_usd: 0.01,
                ..config()
            },
            WSOL,
            9,
            USDC_PRICE,
        );
        assert_eq!(
            calculator.calculate(&bonk_sell(1_000 * SOL), &bonk_at(PAR)),
            50_000_000
        );
    }

    #[test]
    #[should_panic(expected = "cannot be converted into reference token atoms")]
    fn negative_absolute_cap_panics() {
        calculator_from(&config::PenaltyCap {
            absolute_cap_usd: -20.,
            ..config()
        });
    }

    #[test]
    fn missing_price_falls_back_to_the_absolute_cap() {
        assert_eq!(
            calculator().calculate(&bonk_sell(SOL), &HashMap::new()),
            BOUND
        );
    }

    /// Edge values and every magnitude between them. Uniform `u64`s would
    /// overflow nearly every volume and saturate nearly every bound, leaving
    /// the factor untested.
    fn magnitudes() -> impl Strategy<Value = u64> {
        prop_oneof![
            1 => Just(0),
            1 => Just(1),
            1 => Just(u64::MAX),
            // Picks the bit width first, to even out the distribution: small
            // values come up as often as large ones.
            7 => (0..u64::BITS).prop_flat_map(|shift| 0..=(u64::MAX >> shift)),
        ]
    }

    // The cap never goes above the USD bound or above the volume times the
    // factor, whatever the amounts, prices and configuration.
    proptest! {
        #[test]
        fn cap_never_exceeds_the_bound_or_the_factored_volume(
            amount in magnitudes(),
            price in magnitudes(),
            sell_side in proptest::bool::ANY,
            // Scaled by 10^6: a [`PenaltyFactor`] must be a multiple of it.
            factor in prop_oneof![Just(0), Just(999_999), 0..1_000_000u64],
            // An `f64` holds whole atoms exactly only up to 2^53.
            absolute_cap_atoms in magnitudes().prop_map(|atoms| atoms >> 11),
            usd_price in magnitudes(),
        ) {
            // Zero decimals make the USD bound the generated atoms.
            let calculator = PenaltyCapCalculator::new(
                &config::PenaltyCap {
                    default_factor: (factor as f64 / 1_000_000.).try_into().unwrap(),
                    absolute_cap_usd: absolute_cap_atoms as f64,
                    ..config()
                },
                WSOL,
                0,
                usd_price,
            );
            let (kind, sell, buy) = if sell_side {
                (OrderKind::Sell, (BONK, amount), (USDC, 1))
            } else {
                (OrderKind::Buy, (USDC, 1), (BONK, amount))
            };
            let cap = calculator.calculate(&order(kind, sell, buy), &bonk_at(price));
            let bound = calculator.absolute_cap();

            prop_assert!(cap <= bound);
            // The volume the cap is a fraction of, computed exactly rather
            // than with the implementation's arithmetic.
            let volume = u128::from(amount) * u128::from(price)
                / u128::from(Solana::NATIVE_PRICE_DENOMINATOR);
            match u64::try_from(volume) {
                Ok(volume) => prop_assert!(
                    u128::from(cap) <= u128::from(volume) * u128::from(factor) / 1_000_000
                ),
                Err(_) => prop_assert_eq!(cap, bound),
            }
        }
    }

    #[test]
    fn overflowing_volume_falls_back_to_the_absolute_cap() {
        // The zero factor tells the bound apart from a factor applied to a
        // saturated volume.
        let calculator = calculator_from(&config::PenaltyCap {
            default_factor: 0.0.try_into().unwrap(),
            ..config()
        });
        assert_eq!(
            calculator.calculate(&bonk_sell(u64::MAX), &bonk_at(u64::MAX)),
            BOUND
        );
        // At par the volume is the amount: the largest one that fits, and
        // the first that does not.
        assert_eq!(calculator.calculate(&bonk_sell(u64::MAX), &bonk_at(PAR)), 0);
        assert_eq!(
            calculator.calculate(&bonk_sell(u64::MAX), &bonk_at(PAR + 1)),
            BOUND
        );
    }

    #[test]
    fn absolute_cap_saturates_instead_of_overflowing() {
        // $2,000 is 2 * 10^9 atoms: twice `u64::MAX` lamports at this price.
        let calculator = calculator_from(&config::PenaltyCap {
            absolute_cap_usd: 2_000.,
            ..config()
        });
        calculator.set_usd_price(u64::MAX);
        assert_eq!(calculator.absolute_cap(), u64::MAX);
        assert_eq!(
            calculator.calculate(&bonk_sell(SOL), &bonk_at(PAR)),
            400_000
        );
    }
}
