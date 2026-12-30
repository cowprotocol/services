//! Tests of the forward fee math against the backward math it inverts.

use {
    crate::{
        FeePolicy,
        FeeShares,
        Order,
        Quote,
        Side,
        adjust_quote_to_order_limits,
        apply_protocol_fees,
        fee_before_settlement,
        fee_shares_before_settlement,
        protocol_fees_by_policy,
        surplus_over_limit,
        tighten_limit,
    },
    chain_types::{
        Amount,
        ChainTypes,
        MathError,
        evm::{Address, Evm, OrderUid, U256},
        solana::{IntentHash, Pubkey, Solana},
    },
    rand::{Rng, SeedableRng, rngs::StdRng},
};

fn evm_uid(digest: u8, owner: u8) -> OrderUid {
    let mut bytes = [digest; 56];
    bytes[32..52].copy_from_slice(&[owner; 20]);
    OrderUid(bytes)
}

fn sol_uid(n: u8) -> IntentHash {
    IntentHash([n; 32])
}

/// A Solana fill: the signed limit and the legs it executed at.
fn fill(
    side: Side,
    sell_amount: u64,
    buy_amount: u64,
    executed_sell: u64,
    executed_buy: u64,
) -> Order<Solana> {
    Order {
        uid: sol_uid(1),
        sell_token: Pubkey([1; 32]),
        buy_token: Pubkey([2; 32]),
        sell_amount,
        buy_amount,
        executed_sell,
        executed_buy,
        side,
    }
}

#[test]
fn volume_fee_moves_a_sell_fill_down() {
    let mut fill = fill(Side::Sell, 1_000, 1_800, 1_000, 2_000);
    let fee = apply_protocol_fees(&mut fill, &[FeePolicy::Volume { factor: 0.1 }]).unwrap();
    assert_eq!(fee, 200);
    assert_eq!((fill.executed_sell, fill.executed_buy), (1_000, 1_800));
}

#[test]
fn volume_fee_moves_a_buy_fill_up() {
    let mut fill = fill(Side::Buy, 1_200, 1_000, 1_000, 1_000);
    let fee = apply_protocol_fees(&mut fill, &[FeePolicy::Volume { factor: 0.1 }]).unwrap();
    assert_eq!(fee, 100);
    assert_eq!((fill.executed_sell, fill.executed_buy), (1_100, 1_000));
}

/// Surplus 200 at a factor of one half is 100, the volume cap at 1% of the
/// 2000 bought is 20.
#[test]
fn surplus_fee_is_capped_by_volume() {
    let policy = FeePolicy::Surplus {
        factor: 0.5,
        max_volume_factor: 0.01,
    };
    let mut capped = fill(Side::Sell, 1_000, 1_800, 1_000, 2_000);
    let shares = fee_shares_before_settlement(&capped, &policy).unwrap();
    assert_eq!(
        shares,
        FeeShares {
            surplus: Some(100),
            volume: 20,
        }
    );
    let fee = apply_protocol_fees(&mut capped, &[policy]).unwrap();
    assert_eq!(fee, shares.fee());
    assert_eq!(fee, 20);
    assert_eq!(capped.executed_buy, 1_980);

    let mut uncapped = fill(Side::Sell, 1_000, 1_800, 1_000, 2_000);
    let fee = apply_protocol_fees(
        &mut uncapped,
        &[FeePolicy::Surplus {
            factor: 0.5,
            max_volume_factor: 0.5,
        }],
    )
    .unwrap();
    assert_eq!(fee, 100);
    assert_eq!(uncapped.executed_buy, 1_900);
}

/// The quote buys 1900 for the order's 1000, better than the 1800 limit, so
/// the improvement is 100 over the quote.
#[test]
fn price_improvement_fee_is_over_the_better_of_quote_and_limit() {
    let quote = Quote {
        sell_amount: 1_000,
        buy_amount: 1_900,
        fee: 0,
        solver: Pubkey([9; 32]),
    };
    let mut fill = fill(Side::Sell, 1_000, 1_800, 1_000, 2_000);
    let fee = apply_protocol_fees(
        &mut fill,
        &[FeePolicy::PriceImprovement {
            factor: 0.5,
            max_volume_factor: 0.5,
            quote,
        }],
    )
    .unwrap();
    assert_eq!(fee, 50);
    assert_eq!(fill.executed_buy, 1_950);
}

fn quote(sell_amount: u64, buy_amount: u64, fee: u64) -> Quote<Solana> {
    Quote {
        sell_amount,
        buy_amount,
        fee,
        solver: Pubkey([9; 32]),
    }
}

/// 5 ETH against 10,000 USDC with a network fee of 150,000 gas at 0.03 gwei,
/// and volume fees of 2 bps and 1%.
#[test]
fn volume_fees_worsen_the_quote() {
    let quote = quote(5_000_000_000_000_000_000, 10_000_000_000, 4_500_000_000_000);
    let factors = [Some(0.0002), Some(0.01), None];
    assert_eq!(
        quote.after_volume_fees(Side::Sell, factors),
        self::quote(5_000_000_000_000_000_000, 9_898_011_092, 0)
    );
    assert_eq!(
        quote.after_volume_fees(Side::Buy, factors),
        self::quote(5_051_014_545_909_000_000, 10_000_000_000, 0)
    );
}

#[test]
fn the_quote_stays_without_volume_fees_ahead_of_the_others() {
    let quote = quote(1_000, 2_000, 10);
    for factors in [
        vec![],
        vec![None],
        vec![None, Some(0.0002)],
        vec![None, Some(0.0002), Some(0.01), None],
    ] {
        for side in [Side::Sell, Side::Buy] {
            assert_eq!(quote.after_volume_fees(side, factors.clone()), quote);
        }
    }
}

/// Volume fees of 2 bps and 1%, then price improvement fees of 50% and 99%,
/// both measured against `quote` after the volume fees.
fn volume_then_price_improvement(quote: Quote<Solana>, side: Side) -> [FeePolicy<Solana>; 4] {
    let quote = quote.after_volume_fees(side, [Some(0.0002), Some(0.01), None, None]);
    let price_improvement = |factor| FeePolicy::PriceImprovement {
        factor,
        max_volume_factor: 0.5,
        quote,
    };
    [
        FeePolicy::Volume { factor: 0.0002 },
        FeePolicy::Volume { factor: 0.01 },
        price_improvement(0.5),
        price_improvement(0.99),
    ]
}

/// The quote buys 10,000 USDC and the fill 10,010. Every fee takes its share
/// and the trader keeps 0.5% of the improvement.
#[test]
fn every_price_improvement_fee_takes_its_share_after_volume_fees() {
    let policies = volume_then_price_improvement(quote(1_000, 10_000_000_000, 0), Side::Sell);
    let mut fill = fill(Side::Sell, 1_000, 1, 1_000, 10_010_000_000);
    let fees = policies.map(|policy| apply_protocol_fees(&mut fill, &[policy]).unwrap());
    assert_eq!(fees, [2_002_000, 100_079_980, 4_949_010, 4_899_519]);
    assert_eq!(fill.executed_buy, 9_898_069_491);
}

#[test]
fn a_fill_at_the_quote_pays_only_volume_fees() {
    let (sell_amount, buy_amount) = (7_777_777, 12_345_678);
    for (side, limit_sell, limit_buy) in [
        (Side::Sell, sell_amount, 1),
        (Side::Buy, 2 * sell_amount, buy_amount),
    ] {
        let policies = volume_then_price_improvement(quote(sell_amount, buy_amount, 0), side);
        let mut fill = fill(side, limit_sell, limit_buy, sell_amount, buy_amount);
        let fees = policies.map(|policy| apply_protocol_fees(&mut fill, &[policy]).unwrap());
        assert!(fees[0] > 0 && fees[1] > 0, "{fees:?}");
        assert_eq!(fees[2..], [0, 0]);
    }
}

/// Net of its fee the quote buys 17,143 for 21,000, or 16,326 for the order's
/// 20,000, short of the order's 19,000 limit, which stays.
#[test]
fn a_sell_quote_worse_than_the_limit_keeps_the_limit() {
    let order = fill(Side::Sell, 20_000, 19_000, 20_000, 19_000);
    let limits = adjust_quote_to_order_limits(&order, &quote(21_000, 18_000, 1_000)).unwrap();
    assert_eq!((limits.sell, limits.buy), (20_000, 19_000));
}

/// With its fee the quote sells 22,000 for 18,000, or 23,222 for the order's
/// 19,000, over the order's 20,000 limit, which stays.
#[test]
fn a_buy_quote_worse_than_the_limit_keeps_the_limit() {
    let order = fill(Side::Buy, 20_000, 19_000, 20_000, 19_000);
    let limits = adjust_quote_to_order_limits(&order, &quote(21_000, 18_000, 1_000)).unwrap();
    assert_eq!((limits.sell, limits.buy), (20_000, 19_000));
}

/// The quote's 2,000 sell token fee is worth 5,000 at its rate, so net of it
/// the quote buys 20,000 for the order's 10,000, which replaces the order's
/// 10,000 limit.
#[test]
fn a_sell_quote_better_than_the_limit_replaces_it_net_of_its_fee() {
    let order = fill(Side::Sell, 10_000, 10_000, 10_000, 10_000);
    let limits = adjust_quote_to_order_limits(&order, &quote(10_000, 25_000, 2_000)).unwrap();
    assert_eq!((limits.sell, limits.buy), (10_000, 20_000));
}

/// With its fee the quote sells 18,000 for the order's 10,000, which replaces
/// the order's 20,000 limit.
#[test]
fn a_buy_quote_better_than_the_limit_replaces_it_with_its_fee() {
    let order = fill(Side::Buy, 20_000, 10_000, 20_000, 10_000);
    let limits = adjust_quote_to_order_limits(&order, &quote(17_000, 10_000, 1_000)).unwrap();
    assert_eq!((limits.sell, limits.buy), (18_000, 10_000));
}

/// The volume fee lands the fill on its limit, so the surplus policy after it
/// takes nothing.
#[test]
fn policies_apply_in_list_order() {
    let mut fill = fill(Side::Sell, 1_000, 1_800, 1_000, 2_000);
    let fee = apply_protocol_fees(
        &mut fill,
        &[
            FeePolicy::Volume { factor: 0.1 },
            FeePolicy::Surplus {
                factor: 0.5,
                max_volume_factor: 1.0,
            },
        ],
    )
    .unwrap();
    assert_eq!(fee, 200);
    assert_eq!(fill.executed_buy, 1_800);
}

#[test]
fn a_fill_under_its_limit_fails_a_surplus_policy() {
    let mut fill = fill(Side::Sell, 1_000, 1_800, 1_000, 1_700);
    let err = apply_protocol_fees(
        &mut fill,
        &[FeePolicy::Surplus {
            factor: 0.5,
            max_volume_factor: 0.5,
        }],
    )
    .unwrap_err();
    assert_eq!(err, MathError::Negative);
}

/// The volume fee pushes the fill under its limit, so the surplus policy after
/// it fails, and the fill keeps the legs it came with.
#[test]
fn a_failed_policy_leaves_the_fill_untouched() {
    let mut fill = fill(Side::Sell, 1_000, 1_800, 1_000, 2_000);
    let err = apply_protocol_fees(
        &mut fill,
        &[
            FeePolicy::Volume { factor: 0.5 },
            FeePolicy::Surplus {
                factor: 0.5,
                max_volume_factor: 0.5,
            },
        ],
    )
    .unwrap_err();
    assert_eq!(err, MathError::Negative);
    assert_eq!((fill.executed_sell, fill.executed_buy), (1_000, 2_000));
}

fn random_policy(rng: &mut StdRng) -> FeePolicy<Solana> {
    let factor = rng.random_range(0.0..=0.5);
    let max_volume_factor = rng.random_range(0.0..=0.5);
    match rng.random_range(0..3) {
        0 => FeePolicy::Volume { factor },
        1 => FeePolicy::Surplus {
            factor,
            max_volume_factor,
        },
        _ => {
            let sell_amount = rng.random_range(1..=1u64 << 48);
            FeePolicy::PriceImprovement {
                factor,
                max_volume_factor,
                quote: Quote {
                    sell_amount,
                    buy_amount: rng.random_range(1..=1u64 << 48),
                    fee: rng.random_range(0..=sell_amount / 2),
                    solver: Pubkey([9; 32]),
                },
            }
        }
    }
}

/// The driver's forward math and the autopilot's backward math agree on a
/// fill: the fees taken before settlement are what the settled legs give
/// back. Factors stay at or below one half. Above it `f / (1 - f)` passes
/// one, and a fee rounded down forward comes back more than an atom off.
/// Each policy rounds within an atom, and an earlier policy's legs are
/// rebuilt from the later one's fee, so `n` policies agree within `2^n - 1`
/// atoms.
#[test]
fn backward_math_recovers_the_forward_fees() {
    let mut rng = StdRng::seed_from_u64(0x5eed);
    for _ in 0..5_000 {
        let side = if rng.random_bool(0.5) {
            Side::Sell
        } else {
            Side::Buy
        };
        let sell_amount = rng.random_range(1..=1u64 << 48);
        let buy_amount = rng.random_range(1..=1u64 << 48);
        let surplus = rng.random_range(0..=1u64 << 47);
        let (executed_sell, executed_buy) = match side {
            Side::Sell => {
                let executed_sell = rng.random_range(1..=sell_amount);
                let at_limit = (u128::from(executed_sell) * u128::from(buy_amount))
                    .div_ceil(u128::from(sell_amount)) as u64;
                (executed_sell, at_limit + surplus)
            }
            Side::Buy => {
                let executed_buy = rng.random_range(1..=buy_amount);
                let at_limit = (u128::from(executed_buy) * u128::from(sell_amount)
                    / u128::from(buy_amount)) as u64;
                (at_limit.saturating_sub(surplus).max(1), executed_buy)
            }
        };
        let engine = fill(side, sell_amount, buy_amount, executed_sell, executed_buy);
        let policies: Vec<FeePolicy<Solana>> = (0..rng.random_range(1..=3))
            .map(|_| random_policy(&mut rng))
            .collect();

        let mut settled = engine.clone();
        let Ok(forward) = apply_protocol_fees(&mut settled, &policies) else {
            continue;
        };
        // The driver drops a fill the fees push under its limit.
        if u128::from(settled.executed_buy) * u128::from(sell_amount)
            < u128::from(settled.executed_sell) * u128::from(buy_amount)
        {
            continue;
        }

        let backward: u64 = protocol_fees_by_policy(&settled, &policies)
            .unwrap()
            .into_iter()
            .sum();
        let tolerance = (1u64 << policies.len()) - 1;
        assert!(
            forward.abs_diff(backward) <= tolerance,
            "{engine:?} {policies:?} forward {forward} backward {backward}"
        );
    }
}

/// A sell fill of 1000 for 2000 against a 1000/1800 limit, 200 over it.
fn evm_sell_fill() -> Order<Evm> {
    Order {
        uid: evm_uid(1, 0xaa),
        sell_token: Address::repeat_byte(1),
        buy_token: Address::repeat_byte(2),
        sell_amount: U256::from(1_000u64),
        buy_amount: U256::from(1_800u64),
        executed_sell: U256::from(1_000u64),
        executed_buy: U256::from(2_000u64),
        side: Side::Sell,
    }
}

/// The last policy is measured at the settled legs, each earlier one at the
/// legs its successors' fees rebuild, and the fees come back in list order.
#[test]
fn protocol_fees_by_policy_unwinds_from_the_last_policy() {
    let volume = |factor| FeePolicy::<Evm>::Volume { factor };

    let fees = protocol_fees_by_policy(&evm_sell_fill(), &[volume(0.1), volume(0.1)]).unwrap();

    // Last: 2000 * 0.1 / 0.9 = 222. First: (2000 + 222) * 0.1 / 0.9 = 246.
    assert_eq!(fees, vec![U256::from(246u64), U256::from(222u64)]);
}

#[test]
fn no_policies_take_no_fees() {
    assert!(
        protocol_fees_by_policy(&evm_sell_fill(), &[])
            .unwrap()
            .is_empty()
    );
}

/// The limit scales to the executed part of the fill.
#[test]
fn surplus_over_limit_scales_the_limit_to_the_fill() {
    assert_eq!(
        surplus_over_limit(&evm_sell_fill()).unwrap(),
        U256::from(200u64)
    );

    // 900 of the 1800 buy limit for 450 sell: the scaled limit is 500.
    let buy_fill = Order::<Evm> {
        executed_sell: U256::from(450u64),
        executed_buy: U256::from(900u64),
        side: Side::Buy,
        ..evm_sell_fill()
    };
    assert_eq!(surplus_over_limit(&buy_fill).unwrap(), U256::from(50u64));
}

/// Legs of 2^150 sold and 2^120 bought multiply past `U256`. The forward fee
/// measures the surplus on the legs themselves, while the backward math
/// overflows on their product.
#[test]
fn huge_legs_overflow_only_the_backward_math() {
    let huge = Order::<Evm> {
        sell_amount: U256::ONE << 150,
        buy_amount: U256::ONE,
        executed_sell: U256::ONE << 150,
        executed_buy: U256::ONE << 120,
        ..evm_sell_fill()
    };
    let policy = FeePolicy::Surplus {
        factor: 0.5,
        max_volume_factor: 1.0,
    };

    let surplus: U256 = (U256::ONE << 120) - U256::ONE;
    assert_eq!(
        fee_before_settlement(&huge, &policy),
        surplus.try_mul_f64(0.5)
    );
    assert_eq!(surplus_over_limit(&huge), Err(MathError::Overflow));
}

#[test]
fn only_a_volume_policy_moves_the_limit() {
    let volume = |factor| FeePolicy::<Solana>::Volume { factor };
    let surplus = FeePolicy::<Solana>::Surplus {
        factor: 0.5,
        max_volume_factor: 0.5,
    };
    assert_eq!(tighten_limit::<Solana>(&[], Side::Sell, 1_000), 1_000);
    assert_eq!(tighten_limit(&[surplus], Side::Sell, 1_000), 1_000);
    assert_eq!(tighten_limit(&[surplus], Side::Buy, 1_000), 1_000);
    assert_eq!(tighten_limit(&[volume(0.0)], Side::Sell, 1_000), 1_000);
    // The fee rounds down: 1111 - 111 reaches 1000, 909 + 90 stays within it.
    assert_eq!(tighten_limit(&[volume(0.1)], Side::Sell, 1_000), 1_111);
    assert_eq!(tighten_limit(&[volume(0.1)], Side::Buy, 1_000), 909);
    assert_eq!(tighten_limit(&[volume(0.1)], Side::Sell, 0), 0);
}

/// The fill meets the last policy last, so it tightens the limit first: 1000
/// under 20% needs 1249, and 1249 under 10% needs 1387. The other order would
/// need 1388.
#[test]
fn later_policies_tighten_first() {
    let policies = [
        FeePolicy::<Solana>::Volume { factor: 0.1 },
        FeePolicy::Volume { factor: 0.2 },
    ];
    assert_eq!(tighten_limit(&policies, Side::Sell, 1_000), 1_387);
}

#[test]
fn a_minimum_buy_whose_fee_overflows_saturates() {
    let volume = [FeePolicy::<Solana>::Volume { factor: 0.5 }];
    assert_eq!(tighten_limit(&volume, Side::Sell, u64::MAX), u64::MAX);
    let volume = [FeePolicy::<Evm>::Volume { factor: 0.5 }];
    assert_eq!(tighten_limit(&volume, Side::Sell, U256::MAX), U256::MAX);
}

#[test]
fn a_maximum_sell_whose_fee_overflows_drops_to_zero() {
    let volume = [FeePolicy::<Evm>::Volume { factor: 0.1 }];
    assert_eq!(tighten_limit(&volume, Side::Buy, U256::MAX), U256::ZERO);
}

#[test]
fn a_factor_of_one_leaves_no_reachable_limit() {
    let volume = [FeePolicy::<Solana>::Volume { factor: 1.0 }];
    assert_eq!(tighten_limit(&volume, Side::Sell, 1_000), u64::MAX);
    assert_eq!(tighten_limit(&volume, Side::Buy, 1_000), 0);
    let volume = [FeePolicy::<Evm>::Volume { factor: 1.0 }];
    let limit = U256::from(1_000u64);
    assert_eq!(tighten_limit(&volume, Side::Sell, limit), U256::MAX);
    assert_eq!(tighten_limit(&volume, Side::Buy, limit), U256::ZERO);
}

/// A factor just under 1 needs millions of rounds to reach the boundary, so
/// the limit gives up and no fill can meet it.
#[test]
fn a_factor_just_under_one_gives_up() {
    let volume = [FeePolicy::<Evm>::Volume { factor: 0.999_999 }];
    let limit = U256::from(10u64).pow(U256::from(18));
    assert_eq!(tighten_limit(&volume, Side::Sell, limit), U256::MAX);
    assert_eq!(tighten_limit(&volume, Side::Buy, limit), U256::ZERO);
}

#[test]
fn a_factor_of_0_8_reaches_the_boundary_of_a_huge_limit() {
    let volume = [FeePolicy::<Evm>::Volume { factor: 0.8 }];
    let limit = U256::from(10u64).pow(U256::from(55));
    assert!(tighten_limit(&volume, Side::Sell, limit) < U256::MAX);
    assert!(tighten_limit(&volume, Side::Buy, limit) > U256::ZERO);
}

#[test]
fn a_maximum_sell_at_u64_max_fits_with_its_fee() {
    let max_sell = tighten_limit(
        &[FeePolicy::<Solana>::Volume { factor: 0.5 }],
        Side::Buy,
        u64::MAX,
    );
    assert!(
        max_sell
            .checked_add(max_sell.try_mul_f64(0.5).unwrap())
            .is_some()
    );
}

/// A fill at exactly the tightened limit keeps `limit` after the volume fee,
/// and a fill one atom worse does not, on both sides.
fn assert_exact_boundary<C: ChainTypes>(
    base: &Order<C>,
    factor: f64,
    limit: C::Amount,
    atom: C::Amount,
) {
    let volume = [FeePolicy::Volume { factor }];
    let after_fee = |side, executed_sell, executed_buy| {
        let mut fill = Order {
            side,
            executed_sell,
            executed_buy,
            ..base.clone()
        };
        apply_protocol_fees(&mut fill, &volume).unwrap();
        fill
    };

    let min_buy = tighten_limit(&volume, Side::Sell, limit);
    assert!(
        after_fee(Side::Sell, atom, min_buy).executed_buy >= limit,
        "sell factor={factor} limit={limit:?}"
    );
    assert!(
        after_fee(Side::Sell, atom, min_buy.try_sub(atom).unwrap()).executed_buy < limit,
        "sell factor={factor} limit={limit:?}"
    );

    let max_sell = tighten_limit(&volume, Side::Buy, limit);
    assert!(
        after_fee(Side::Buy, max_sell, atom).executed_sell <= limit,
        "buy factor={factor} limit={limit:?}"
    );
    assert!(
        after_fee(Side::Buy, max_sell.try_add(atom).unwrap(), atom).executed_sell > limit,
        "buy factor={factor} limit={limit:?}"
    );
}

const BOUNDARY_FACTORS: [f64; 5] = [0.0001, 0.001, 0.05, 0.25, 0.5];

#[test]
fn tightened_limit_is_the_exact_boundary_of_the_solana_fee() {
    let base = fill(Side::Sell, 1, 1, 1, 1);
    for factor in BOUNDARY_FACTORS {
        for limit in [1, 3, 1_000, 12_345, 1_000_000_000_000] {
            assert_exact_boundary(&base, factor, limit, 1);
        }
    }
}

#[test]
fn tightened_limit_is_the_exact_boundary_of_the_evm_fee() {
    let base = evm_sell_fill();
    for factor in BOUNDARY_FACTORS {
        for exponent in [0, 3, 12, 18, 30, 50] {
            for offset in [0u64, 1, 7] {
                let limit = U256::from(10u64).pow(U256::from(exponent)) + U256::from(offset);
                assert_exact_boundary(&base, factor, limit, U256::ONE);
            }
        }
    }
}
