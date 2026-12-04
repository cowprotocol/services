//! Outbound `/solve` request: the auction the driver posts to a solver engine.
//!
//! The wire format matches `solana-solvers/src/dto/auction.rs`.

use {
    crate::{
        domain::{
            self,
            Side,
            execution_cost::Charge,
            order_uid::OrderUid,
            protocol_fee::FeePolicy,
            solver_fee::SolverFee,
        },
        infra::blockchain::associated_token_address,
    },
    cow_settlement_interface::{
        data::intent::ENCODED_NATIVE_SOL_TRANSFER,
        pda::buffer::find_buffer_pda,
        token_program::TokenProgram,
    },
    serde::Serialize,
    serde_with::{DisplayFromStr, serde_as},
    solana_sdk::pubkey::Pubkey,
    spl_token_interface::native_mint,
    std::collections::HashMap,
};

/// The auction the driver posts to `/solve`.
#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Auction {
    /// `None` when the auction prices a quote instead of a competition.
    pub id: Option<i64>,
    /// Settlement signer the swap instructions are built for.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub taker: Pubkey,
    pub orders: Vec<Order>,
    /// Absolute deadline by which solutions must be returned.
    pub deadline: chrono::DateTime<chrono::Utc>,
    #[serde_as(as = "HashMap<DisplayFromStr, _>")]
    pub tokens: HashMap<Pubkey, Token>,
    /// The token balance of each buy-mint buffer an order's swap pays into,
    /// by buffer address. The settlement can pay a sell out of it on top of
    /// what the swap delivers. Empty for a quote.
    #[serde_as(as = "HashMap<DisplayFromStr, DisplayFromStr>")]
    pub buffer_balances: HashMap<Pubkey, u64>,
}

#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    /// Lamports per 10^9 atoms of the token.
    #[serde_as(as = "DisplayFromStr")]
    pub reference_price: u64,
}

/// One order to quote.
#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub uid: OrderUid,
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub sell_mint: Pubkey,
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub buy_mint: Pubkey,
    /// The account the swap output lands in: the buy-mint buffer, or the
    /// taker's wSOL ATA for an order buying native SOL. The route must leave
    /// that ATA open: the settlement closes it after the swap to unwrap the
    /// payouts.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub buy_destination: Pubkey,
    /// Sell-mint units a fill may take now, what prior fills left scaled to
    /// what the owner's account funds: for a sell order the amount to fill,
    /// for a buy order the most the fill may take.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub sell_amount: u64,
    /// Buy-mint units a fill may deliver now, scaled like `sell_amount`: for
    /// a buy order the amount to fill, for a sell order the least the fill
    /// must deliver.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub buy_amount: u64,
    /// Sell amount for a sell, buy amount for a buy.
    ///
    /// TODO: remove once external solvers read `sellAmount`/`buyAmount`.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub amount: u64,
    /// The signed sell amount, before prior fills and the solver fee.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub full_sell_amount: u64,
    /// The signed buy amount, before prior fills and the solver fee.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub full_buy_amount: u64,
    pub side: Side,
    /// Whether a fill may stop short of the order amount.
    pub partially_fillable: bool,
    /// True when the order's buy token account does not exist on chain
    /// yet. The settlement creates it and the solver keypair pays its rent,
    /// so the solution should price that rent in, at the rent of the buy
    /// mint's token program.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub missing_buy_token_account: bool,
    /// The order's penalty cap in lamports. Absent when the autopilot sent
    /// no cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde_as(as = "Option<serde_with::DisplayFromStr>")]
    pub penalty_cap_native: Option<u64>,
}

impl Order {
    pub fn target_amount(&self) -> u64 {
        match self.side {
            Side::Sell => self.sell_amount,
            Side::Buy => self.buy_amount,
        }
    }

    /// Build the wire order from a domain order, the taker and the settlement
    /// program id. The volume fees among `policies` tighten the limit leg
    /// first, then `cut` moves it by what the driver cuts from the fill, and
    /// `fee` tightens it last: a sell order's minimum buy rises, a buy
    /// order's maximum sell falls. A minimum buy past `u64::MAX` saturates:
    /// no fill can meet it.
    ///
    /// The swap output must land in the buy-mint buffer PDA so that
    /// `FinalizeSettle` can push it to the user's buy token account. Solvers
    /// swap into token accounts, so a native SOL buy goes out as a wSOL buy
    /// into the taker's wSOL ATA.
    ///
    /// The wire format does not specify how the sell tokens are ultimately
    /// used, so the driver defaults `BeginSettle` to pull sell tokens into the
    /// taker's sell ATA. A future optimization can let solvers report per-order
    /// pull destinations so the driver routes directly to their chosen
    /// accounts.
    fn new(
        order: &domain::Order,
        taker: Pubkey,
        program_id: Pubkey,
        cut: u64,
        fee: Option<SolverFee>,
        policies: &[FeePolicy],
        missing_buy_token_account: bool,
    ) -> Self {
        let tighten_for_solver_fee =
            |side, limit| fee.map_or(limit, |fee| fee.tighten_limit(side, limit));
        let available = order.available();
        let (sell_amount, buy_amount) = match order.side {
            Side::Sell => {
                let min_buy = protocol_fees::tighten_limit(
                    policies,
                    protocol_fees::Side::Sell,
                    available.buy,
                );
                (
                    available.sell,
                    tighten_for_solver_fee(Side::Sell, min_buy.saturating_add(cut)),
                )
            }
            Side::Buy => {
                let max_sell = protocol_fees::tighten_limit(
                    policies,
                    protocol_fees::Side::Buy,
                    available.sell,
                );
                (
                    tighten_for_solver_fee(Side::Buy, max_sell.saturating_sub(cut)),
                    available.buy,
                )
            }
        };
        let (buy_mint, buy_destination) = if order.buys_native_sol() {
            (
                native_mint::ID,
                associated_token_address(&taker, &native_mint::ID, TokenProgram::SplToken),
            )
        } else {
            (
                order.buy_token,
                find_buffer_pda(&program_id, &order.buy_token).0,
            )
        };
        Self {
            uid: order.uid,
            sell_mint: order.sell_token,
            buy_mint,
            buy_destination,
            sell_amount,
            buy_amount,
            amount: match order.side {
                Side::Sell => sell_amount,
                Side::Buy => buy_amount,
            },
            full_sell_amount: order.sell_amount,
            full_buy_amount: order.buy_amount,
            side: order.side,
            partially_fillable: order.partially_fillable,
            missing_buy_token_account,
            penalty_cap_native: None,
        }
    }
}

impl Auction {
    /// Build the wire auction from the domain auction.
    ///
    /// The `taker` is the solver that signs the settlement transaction, and its
    /// wSOL ATA receives native SOL buys. `program_id` derives the buy-mint
    /// buffer PDA that every other order swaps into. `charge` decides each
    /// order's limit leg and flag, see [`Charge`], and the auction's volume
    /// fee policies tighten the limit leg before it.
    pub fn new(
        auction: &domain::Auction,
        taker: Pubkey,
        program_id: Pubkey,
        charge: &Charge,
        buffer_balances: Option<&HashMap<Pubkey, u64>>,
    ) -> Self {
        Self {
            id: auction.id.map(|id| id.get()),
            taker,
            orders: auction
                .orders
                .iter()
                .filter_map(|order| {
                    let (cut, fee, missing_buy_token_account) = match charge {
                        Charge::Engine {
                            missing_buy_token_accounts,
                        } => (0, None, missing_buy_token_accounts.contains(&order.uid)),
                        Charge::Driver { cuts, fee } => (*cuts.get(&order.uid)?, *fee, false),
                    };
                    let policies = auction
                        .fee_policies
                        .get(&order.uid)
                        .map_or(&[][..], Vec::as_slice);
                    Some(Order {
                        penalty_cap_native: auction.penalty_caps.get(&order.uid).copied(),
                        ..Order::new(
                            order,
                            taker,
                            program_id,
                            cut,
                            fee,
                            policies,
                            missing_buy_token_account,
                        )
                    })
                })
                .collect(),
            deadline: auction.deadline,
            tokens: tokens(&auction.native_prices),
            buffer_balances: buffer_balances.cloned().unwrap_or_default(),
        }
    }
}

/// Engines see native SOL buys as wSOL buys, see `Order::new`, so a native
/// SOL price is keyed under the wSOL mint. An auction pricing both collides
/// on the same value: a wSOL atom is a lamport, so either key is 10^9.
fn tokens(native_prices: &HashMap<Pubkey, u64>) -> HashMap<Pubkey, Token> {
    native_prices
        .iter()
        .map(|(&token, &reference_price)| {
            let mint = if token == ENCODED_NATIVE_SOL_TRANSFER {
                native_mint::ID
            } else {
                token
            };
            (mint, Token { reference_price })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use {super::*, crate::domain::Side, serde_json::json};

    fn pubkey(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    /// Pins the outbound `/solve` request shape against the literal the
    /// `solana-solvers` `Auction` deserializes.
    #[test]
    fn wire_format_is_stable() {
        let program_id = pubkey(0xaa);
        let taker = pubkey(3);
        let buy_mint = pubkey(2);
        let json = json!({
            "id": 1,
            "taker": taker.to_string(),
            "orders": [{
                "uid": format!("0x{}", "08".repeat(32)),
                "sellMint": pubkey(1).to_string(),
                "buyMint": buy_mint.to_string(),
                "buyDestination": find_buffer_pda(&program_id, &buy_mint).0.to_string(),
                "sellAmount": "1000",
                "buyAmount": "2000",
                "amount": "1000",
                "fullSellAmount": "1000",
                "fullBuyAmount": "2000",
                "side": "sell",
                "partiallyFillable": false,
            }],
            "deadline": "2026-01-01T00:00:00Z",
            "tokens": {
                (pubkey(1).to_string()): {"referencePrice": "1500000000"},
            },
            "bufferBalances": {
                (find_buffer_pda(&program_id, &buy_mint).0.to_string()): "5000",
            },
        });

        let expected = Auction {
            id: Some(1),
            taker,
            orders: vec![Order {
                uid: OrderUid([8; 32]),
                sell_mint: pubkey(1),
                buy_mint,
                buy_destination: find_buffer_pda(&program_id, &buy_mint).0,
                sell_amount: 1_000,
                buy_amount: 2_000,
                amount: 1_000,
                full_sell_amount: 1_000,
                full_buy_amount: 2_000,
                side: Side::Sell,
                partially_fillable: false,
                missing_buy_token_account: false,
                penalty_cap_native: None,
            }],
            deadline: chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            tokens: HashMap::from([(
                pubkey(1),
                Token {
                    reference_price: 1_500_000_000,
                },
            )]),
            buffer_balances: HashMap::from([(find_buffer_pda(&program_id, &buy_mint).0, 5_000)]),
        };

        let actual = serde_json::to_value(&expected).unwrap();
        assert_eq!(actual, json);
    }

    fn domain_order(side: Side) -> domain::Order {
        domain::Order {
            uid: OrderUid([8; 32]),
            owner: pubkey(0x22),
            receiver: None,
            sell_token: pubkey(1),
            buy_token: pubkey(2),
            sell_token_account: pubkey(0x55),
            buy_token_account: pubkey(0x66),
            sell_amount: 1_000,
            buy_amount: 1_000,
            valid_to: u32::MAX,
            side,
            partially_fillable: false,
            order_pda: pubkey(0x67),
            app_data: [0x77; 32],
            executed: 0,
            sell_balance: None,
        }
    }

    /// A partially fillable order whose account holds less than its remainder
    /// goes out scaled to the balance: 500 of 1000 held sells 500 for 500.
    #[test]
    fn the_sell_balance_caps_the_legs_sent_to_solvers() {
        let order = domain::Order {
            partially_fillable: true,
            sell_balance: Some(500),
            ..domain_order(Side::Sell)
        };
        let order = Order::new(&order, pubkey(3), pubkey(0xaa), 0, None, &[], false);
        assert_eq!(
            (order.sell_amount, order.buy_amount, order.amount),
            (500, 500, 500)
        );
        assert_eq!(
            (order.full_sell_amount, order.full_buy_amount),
            (1_000, 1_000)
        );
    }

    #[test]
    fn without_a_fee_both_legs_are_the_signed_amounts() {
        let order = Order::new(
            &domain_order(Side::Sell),
            pubkey(3),
            pubkey(0xaa),
            0,
            None,
            &[],
            false,
        );
        assert_eq!((order.sell_amount, order.buy_amount), (1_000, 1_000));
        assert_eq!(
            (order.full_sell_amount, order.full_buy_amount),
            (1_000, 1_000)
        );
    }

    #[test]
    fn the_fee_tightens_the_limit_leg() {
        let fee = Some(SolverFee::try_from(500).unwrap());
        let sell = Order::new(
            &domain_order(Side::Sell),
            pubkey(3),
            pubkey(0xaa),
            0,
            fee,
            &[],
            false,
        );
        assert_eq!((sell.sell_amount, sell.buy_amount), (1_000, 1_053));
        assert_eq!(
            (sell.full_sell_amount, sell.full_buy_amount),
            (1_000, 1_000)
        );

        let buy = Order::new(
            &domain_order(Side::Buy),
            pubkey(3),
            pubkey(0xaa),
            0,
            fee,
            &[],
            false,
        );
        assert_eq!((buy.sell_amount, buy.buy_amount), (952, 1_000));
        assert_eq!((buy.full_sell_amount, buy.full_buy_amount), (1_000, 1_000));
    }

    /// 400 of 1000 sold: 600 is left to sell, the 1000 buy limit scales to
    /// 600 and the fee tightens that to 600 / 0.95 = 631.6. 400 of 1000
    /// bought: 600 is left to buy, the sell limit scales to 600 and the fee
    /// tightens that to 600 / 1.05 = 571.4. The signed amounts go out
    /// untouched.
    #[test]
    fn a_partially_filled_order_sends_the_remaining_legs() {
        let fee = Some(SolverFee::try_from(500).unwrap());
        let sell = domain::Order {
            partially_fillable: true,
            executed: 400,
            ..domain_order(Side::Sell)
        };
        let order = Order::new(&sell, pubkey(3), pubkey(0xaa), 0, fee, &[], false);
        assert_eq!(
            (order.sell_amount, order.buy_amount, order.amount),
            (600, 632, 600)
        );
        assert_eq!(
            (order.full_sell_amount, order.full_buy_amount),
            (1_000, 1_000)
        );
        assert!(order.partially_fillable);

        let buy = domain::Order {
            side: Side::Buy,
            ..sell
        };
        let order = Order::new(&buy, pubkey(3), pubkey(0xaa), 0, fee, &[], false);
        assert_eq!(
            (order.sell_amount, order.buy_amount, order.amount),
            (571, 600, 600)
        );
        assert_eq!(
            (order.full_sell_amount, order.full_buy_amount),
            (1_000, 1_000)
        );
    }

    #[test]
    fn missing_buy_token_account_is_on_the_wire_only_when_flagged() {
        let (taker, program_id) = (pubkey(3), pubkey(0xaa));
        let order = domain_order(Side::Sell);

        let flagged =
            serde_json::to_value(Order::new(&order, taker, program_id, 0, None, &[], true))
                .unwrap();
        assert_eq!(flagged["missingBuyTokenAccount"], json!(true));

        let unflagged =
            serde_json::to_value(Order::new(&order, taker, program_id, 0, None, &[], false))
                .unwrap();
        assert!(unflagged.get("missingBuyTokenAccount").is_none());
    }

    /// A sell order's minimum buy rises by the cut, 1000 to 1050, and the 5%
    /// fee tightens that to 1106. A buy order's maximum sell falls the same
    /// way, to 950 and 904. A cut no fill can absorb leaves a sell order a
    /// minimum buy of `u64::MAX` and a buy order nothing to sell.
    #[test]
    fn the_cut_moves_the_limit_leg_before_the_fee_tightens_it() {
        let fee = Some(SolverFee::try_from(500).unwrap());
        let legs = |side, cut, fee| {
            let order = Order::new(
                &domain_order(side),
                pubkey(3),
                pubkey(0xaa),
                cut,
                fee,
                &[],
                false,
            );
            (order.sell_amount, order.buy_amount)
        };
        assert_eq!(legs(Side::Sell, 50, None), (1_000, 1_050));
        assert_eq!(legs(Side::Sell, 50, fee), (1_000, 1_106));
        assert_eq!(legs(Side::Sell, u64::MAX, None), (1_000, u64::MAX));
        assert_eq!(legs(Side::Buy, 50, None), (950, 1_000));
        assert_eq!(legs(Side::Buy, 50, fee), (904, 1_000));
        assert_eq!(legs(Side::Buy, 1_001, None), (0, 1_000));
    }

    /// The volume policy raises a sell order's 1000 minimum buy to 1001, the
    /// least leg 0.1% leaves at 1000, the cut moves it to 1051 and the fee
    /// tightens that to 1107. A buy order's maximum sell falls to 999, 949
    /// and 903. A surplus policy moves nothing.
    #[test]
    fn a_volume_policy_tightens_the_limit_before_the_cut_and_the_fee() {
        let fee = Some(SolverFee::try_from(500).unwrap());
        let volume = [FeePolicy::Volume { factor: 0.001 }];
        let surplus = [FeePolicy::Surplus {
            factor: 0.5,
            max_volume_factor: 0.01,
        }];
        let legs = |side, cut, fee, policies: &[FeePolicy]| {
            let order = Order::new(
                &domain_order(side),
                pubkey(3),
                pubkey(0xaa),
                cut,
                fee,
                policies,
                false,
            );
            (order.sell_amount, order.buy_amount)
        };
        assert_eq!(legs(Side::Sell, 0, None, &volume), (1_000, 1_001));
        assert_eq!(legs(Side::Sell, 50, fee, &volume), (1_000, 1_107));
        assert_eq!(legs(Side::Sell, 50, fee, &surplus), (1_000, 1_106));
        assert_eq!(legs(Side::Buy, 0, None, &volume), (999, 1_000));
        assert_eq!(legs(Side::Buy, 50, fee, &volume), (903, 1_000));
        assert_eq!(legs(Side::Buy, 50, fee, &surplus), (904, 1_000));
    }

    #[test]
    fn the_auctions_policies_tighten_the_sent_limit() {
        let order = domain_order(Side::Sell);
        let auction = domain::Auction {
            fee_policies: HashMap::from([(order.uid, vec![FeePolicy::Volume { factor: 0.001 }])]),
            ..domain_auction(vec![order])
        };
        let sent = Auction::new(&auction, pubkey(3), pubkey(0xaa), &Charge::default(), None);
        assert_eq!(sent.orders[0].buy_amount, 1_001);
    }

    #[test]
    fn the_auctions_penalty_cap_is_sent_with_its_order() {
        let order = domain_order(Side::Sell);
        let uncapped = domain::Order {
            uid: OrderUid([9; 32]),
            ..domain_order(Side::Sell)
        };
        let auction = domain::Auction {
            penalty_caps: HashMap::from([(order.uid, 400_000)]),
            ..domain_auction(vec![order, uncapped])
        };
        let sent = Auction::new(&auction, pubkey(3), pubkey(0xaa), &Charge::default(), None);
        let json = serde_json::to_value(&sent).unwrap();
        assert_eq!(json["orders"][0]["penaltyCapNative"], "400000");
        assert!(json["orders"][1].get("penaltyCapNative").is_none());
    }

    fn domain_auction(orders: Vec<domain::Order>) -> domain::Auction {
        domain::Auction {
            id: Some(domain::Id::new(1).unwrap()),
            orders,
            deadline_slot: domain::Slot(0),
            deadline: chrono::Utc::now(),
            creations: HashMap::new(),
            native_prices: HashMap::new(),
            fee_policies: HashMap::new(),
            penalty_caps: HashMap::new(),
        }
    }

    /// Charging the engine sends every order at its signed limit, flagging
    /// the ones whose buy token account is missing. Charging the driver sends
    /// only the orders with a cut, each at its moved limit and unflagged.
    #[test]
    fn the_charge_decides_the_orders_sent_their_limits_and_their_flags() {
        let order = domain_order(Side::Sell);
        let unpriced = domain::Order {
            uid: OrderUid([9; 32]),
            ..domain_order(Side::Sell)
        };
        let auction = domain_auction(vec![order.clone(), unpriced]);

        let engine = Charge::Engine {
            missing_buy_token_accounts: [order.uid].into(),
        };
        let sent = Auction::new(&auction, pubkey(3), pubkey(0xaa), &engine, None);
        assert_eq!(sent.orders.len(), 2);
        assert_eq!(sent.orders[0].buy_amount, 1_000);
        assert!(sent.orders[0].missing_buy_token_account);
        assert!(!sent.orders[1].missing_buy_token_account);

        let driver = Charge::Driver {
            cuts: [(order.uid, 50)].into(),
            fee: Some(SolverFee::try_from(500).unwrap()),
        };
        let sent = Auction::new(&auction, pubkey(3), pubkey(0xaa), &driver, None);
        assert_eq!(sent.orders.len(), 1);
        assert_eq!(sent.orders[0].uid, order.uid);
        assert_eq!(sent.orders[0].buy_amount, 1_106);
        assert!(!sent.orders[0].missing_buy_token_account);
    }

    #[test]
    fn a_token_buy_lands_in_the_buffer_pda() {
        let (taker, program_id) = (pubkey(3), pubkey(0xaa));
        let order = Order::new(
            &domain_order(Side::Sell),
            taker,
            program_id,
            0,
            None,
            &[],
            false,
        );
        assert_eq!(order.buy_mint, pubkey(2));
        assert_eq!(
            order.buy_destination,
            find_buffer_pda(&program_id, &pubkey(2)).0
        );
    }

    #[test]
    fn a_native_sol_buy_goes_out_as_wsol_into_the_takers_ata() {
        let (taker, program_id) = (pubkey(3), pubkey(0xaa));
        let native_buy = domain::Order {
            buy_token: ENCODED_NATIVE_SOL_TRANSFER,
            ..domain_order(Side::Sell)
        };
        let order = Order::new(&native_buy, taker, program_id, 0, None, &[], false);
        assert_eq!(order.buy_mint, native_mint::ID);
        assert_eq!(
            order.buy_destination,
            associated_token_address(&taker, &native_mint::ID, TokenProgram::SplToken)
        );
    }

    #[test]
    fn a_native_sol_price_is_keyed_under_the_wsol_mint() {
        let tokens = tokens(&HashMap::from([(
            ENCODED_NATIVE_SOL_TRANSFER,
            1_000_000_000,
        )]));
        assert_eq!(tokens[&native_mint::ID].reference_price, 1_000_000_000);
    }

    #[test]
    fn a_mint_price_keeps_its_key() {
        let tokens = tokens(&HashMap::from([(pubkey(1), 1_500_000_000)]));
        assert_eq!(tokens[&pubkey(1)].reference_price, 1_500_000_000);
    }

    #[test]
    fn native_sol_and_wsol_prices_collapse_into_one_entry() {
        let tokens = tokens(&HashMap::from([
            (ENCODED_NATIVE_SOL_TRANSFER, 1_000_000_000),
            (native_mint::ID, 1_000_000_000),
        ]));
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[&native_mint::ID].reference_price, 1_000_000_000);
    }
}
