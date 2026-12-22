//! Authorizes each winning solution to settle through the ledger
//! `BufferManagerWrapper`.
//!
//! The wrapper settles a solution only with an autopilot signature over its
//! hash: the `settle` call's tokens, clearing prices and trades, everything
//! but the interactions. The autopilot only knows the solution as the solver
//! proposed it (the orders and the amounts each user gets), so the driver
//! sends the solution's tokens, clearing prices and trades with its bid
//! (`/solve`), and before signing the autopilot checks that they settle
//! exactly those orders, each at least as well for its user.
//! The authorization also signs the sweep threshold of each settled token
//! that has one.

use {
    crate::domain::{
        self,
        auction::order::Side,
        competition::{Solution, TradedOrder},
        settlement::transaction::{self, EncodedTrade},
    },
    alloy::{
        primitives::{Bytes, U256},
        signers::aws::AwsSigner,
    },
    buffer_manager::Eip712Domain,
    configs::autopilot::buffer_manager::BufferManagerConfig,
    eth_domain_types as eth,
    std::collections::{BTreeMap, HashMap, HashSet},
};

pub struct BufferManager {
    domain: Eip712Domain,
    signer: AwsSigner,
    settlement_domain_separator: eth::DomainSeparator,
    weth: eth::WrappedNativeToken,
    sweep_thresholds: BTreeMap<alloy::primitives::Address, U256>,
}

impl BufferManager {
    /// Loads the signing key. Panics if KMS can't provide it, like the
    /// drivers' submission accounts.
    pub async fn new(
        config: &BufferManagerConfig,
        chain_id: u64,
        settlement_domain_separator: eth::DomainSeparator,
        weth: eth::WrappedNativeToken,
    ) -> Self {
        let aws = alloy::signers::aws::aws_config::load_from_env().await;
        let client = alloy::signers::aws::aws_sdk_kms::Client::new(&aws);
        let signer = AwsSigner::new(client, config.signer.0.clone(), Some(chain_id))
            .await
            .expect("failed to load the buffer manager signer from KMS");
        tracing::info!(
            wrapper = ?config.wrapper,
            signer = ?alloy::signers::Signer::address(&signer),
            "settling through the buffer manager wrapper"
        );
        Self {
            domain: buffer_manager::domain(chain_id, config.wrapper),
            signer,
            settlement_domain_separator,
            weth,
            sweep_thresholds: config.sweep_thresholds.clone(),
        }
    }

    /// The signed wrapper data that lets the winner of `solution` settle it
    /// in auction `auction_id` until block `deadline`. Fails if the solution
    /// data its driver sent doesn't settle `solution`.
    pub async fn authorize(
        &self,
        auction_id: domain::auction::Id,
        solution: &Solution,
        deadline: u64,
    ) -> Result<Bytes, Error> {
        let (solution_hash, tokens) =
            check_solution(solution, &self.settlement_domain_separator, self.weth)?;
        let authorization = buffer_manager::authorization(
            solution.solver(),
            u64::try_from(auction_id).map_err(|_| Error::NegativeAuctionId)?,
            U256::from(deadline),
            solution_hash,
            &sweep_thresholds(&self.sweep_thresholds, &tokens),
        );
        buffer_manager::sign(&authorization, &self.domain, &self.signer)
            .await
            .map_err(Error::Sign)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the driver sent no solution data to sign")]
    MissingSolution,
    #[error("the solution data does not decode: {0}")]
    SolutionData(#[from] buffer_manager::Error),
    #[error("the solution's trades don't decode: {0}")]
    Trades(#[from] transaction::Error),
    #[error("the solution data doesn't settle the proposed solution: {0}")]
    Mismatch(Box<Mismatch>),
    #[error("auction ids are never negative")]
    NegativeAuctionId,
    #[error("could not sign the authorization: {0}")]
    Sign(alloy::signers::Error),
}

/// How the solution data differs from the proposed solution.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Mismatch {
    #[error("trades order {0}, which the solution doesn't")]
    UnexpectedOrder(domain::OrderUid),
    #[error("trades order {0} more than once")]
    DuplicateOrder(domain::OrderUid),
    #[error("doesn't trade {0} of the solution's orders")]
    MissingOrders(usize),
    #[error("takes {settled} from the user of order {uid}, more than the proposed {proposed}")]
    SoldMore {
        uid: domain::OrderUid,
        settled: U256,
        proposed: U256,
    },
    #[error("gives {settled} to the user of order {uid}, less than the proposed {proposed}")]
    BoughtLess {
        uid: domain::OrderUid,
        settled: U256,
        proposed: U256,
    },
    #[error("the amounts of order {0} overflow")]
    Math(domain::OrderUid),
}

/// The thresholds of `thresholds` for the tokens a settlement lists: the
/// wrapper only sweeps those.
fn sweep_thresholds(
    thresholds: &BTreeMap<alloy::primitives::Address, U256>,
    tokens: &[alloy::primitives::Address],
) -> BTreeMap<alloy::primitives::Address, U256> {
    tokens
        .iter()
        .filter_map(|token| Some((*token, *thresholds.get(token)?)))
        .collect()
}

/// The solution hash to sign for `solution`, and the settlement's tokens,
/// after checking that its solution data settles it. Only the hash is
/// signed: the data is the driver's, but a settlement that doesn't match it
/// fails the wrapper's check.
fn check_solution(
    solution: &Solution,
    settlement_domain_separator: &eth::DomainSeparator,
    weth: eth::WrappedNativeToken,
) -> Result<(alloy::primitives::B256, Vec<alloy::primitives::Address>), Error> {
    let settle = settle_call(solution)?;
    let trades = transaction::decode_trades(&settle, settlement_domain_separator, weth)?;
    check_trades(&trades, solution.orders()).map_err(|err| Error::Mismatch(Box::new(err)))?;
    Ok((
        buffer_manager::solution_hash(&settle)?,
        buffer_manager::decode_settle(&settle)?.tokens,
    ))
}

/// The `settle` call, without interactions, of `solution`'s solution data.
fn settle_call(solution: &Solution) -> Result<Vec<u8>, Error> {
    let data = solution
        .buffer_manager_solution()
        .ok_or(Error::MissingSolution)?;
    Ok(alloy::sol_types::SolCall::abi_encode(
        &buffer_manager::decode_solution_data(data)?,
    ))
}

/// Checks that `trades` are exactly the orders of the solution, `proposed`,
/// and that the settlement contract takes no more from each user, and gives
/// each no less, than the solution proposed. The ranking scored the proposed
/// amounts, so a settlement can only do better for users than its score.
fn check_trades(
    trades: &[EncodedTrade],
    proposed: &HashMap<domain::OrderUid, TradedOrder>,
) -> Result<(), Mismatch> {
    let mut traded = HashSet::with_capacity(trades.len());
    for trade in trades {
        let order = proposed
            .get(&trade.uid)
            .ok_or(Mismatch::UnexpectedOrder(trade.uid))?;
        if !traded.insert(trade.uid) {
            return Err(Mismatch::DuplicateOrder(trade.uid));
        }
        let (sold, bought) = buffer_manager::TradeExecution {
            sell_order: trade.side == Side::Sell,
            partially_fillable: trade.partially_fillable,
            sell_amount: trade.sell.amount.0,
            buy_amount: trade.buy.amount.0,
            fee_amount: trade.fee_amount.0,
            executed_amount: trade.executed.0,
            sell_price: trade.custom_prices.sell,
            buy_price: trade.custom_prices.buy,
        }
        .transfers()
        .map_err(|_| Mismatch::Math(trade.uid))?;
        if sold > order.executed_sell.0 {
            return Err(Mismatch::SoldMore {
                uid: trade.uid,
                settled: sold,
                proposed: order.executed_sell.0,
            });
        }
        if bought < order.executed_buy.0 {
            return Err(Mismatch::BoughtLess {
                uid: trade.uid,
                settled: bought,
                proposed: order.executed_buy.0,
            });
        }
    }
    match proposed.len() - traded.len() {
        0 => Ok(()),
        missing => Err(Mismatch::MissingOrders(missing)),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::domain::{
            auction::order::{
                AppDataHash,
                BuyTokenDestination,
                SellTokenSource,
                Signature,
                TargetAmount,
            },
            settlement::transaction::ClearingPrices,
        },
        alloy::primitives::Address,
    };

    fn uid(byte: u8) -> domain::OrderUid {
        domain::OrderUid([byte; 56])
    }

    fn asset(token: u8, amount: u64) -> eth::Asset {
        eth::Asset {
            token: Address::repeat_byte(token).into(),
            amount: U256::from(amount).into(),
        }
    }

    /// A fill-or-kill sell order of 1000 A for at least 400 B, settled at
    /// custom prices that give the user 1000 * 5 / 11 = 454.5, rounded up.
    fn trade(byte: u8) -> EncodedTrade {
        EncodedTrade {
            uid: uid(byte),
            sell: asset(0xa, 1000),
            buy: asset(0xb, 400),
            side: Side::Sell,
            receiver: Address::ZERO.into(),
            valid_to: 0,
            app_data: AppDataHash([0; 32]),
            fee_amount: U256::ZERO.into(),
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
            partially_fillable: false,
            signature: Signature::PreSign,
            executed: TargetAmount(U256::from(1000)),
            uniform_prices: None,
            custom_prices: ClearingPrices {
                sell: U256::from(5),
                buy: U256::from(11),
            },
        }
    }

    fn proposed(
        byte: u8,
        executed_sell: u64,
        executed_buy: u64,
    ) -> (domain::OrderUid, TradedOrder) {
        (
            uid(byte),
            TradedOrder {
                side: Side::Sell,
                sell: asset(0xa, 1000),
                buy: asset(0xb, 400),
                executed_sell: U256::from(executed_sell).into(),
                executed_buy: U256::from(executed_buy).into(),
            },
        )
    }

    #[test]
    fn accepts_the_proposed_solution() {
        let solution = [proposed(1, 1000, 455), proposed(2, 1000, 455)].into();
        assert_eq!(check_trades(&[trade(1), trade(2)], &solution), Ok(()));
        // Better for the user than proposed.
        let solution = [proposed(1, 1000, 450)].into();
        assert_eq!(check_trades(&[trade(1)], &solution), Ok(()));
    }

    #[test]
    fn rejects_other_orders() {
        let solution = [proposed(1, 1000, 455), proposed(2, 1000, 455)].into();
        assert_eq!(
            check_trades(&[trade(1), trade(3)], &solution),
            Err(Mismatch::UnexpectedOrder(uid(3)))
        );
        assert_eq!(
            check_trades(&[trade(1), trade(1)], &solution),
            Err(Mismatch::DuplicateOrder(uid(1)))
        );
        assert_eq!(
            check_trades(&[trade(2)], &solution),
            Err(Mismatch::MissingOrders(1))
        );
    }

    #[test]
    fn rejects_worse_amounts_for_the_user() {
        let solution = [proposed(1, 1000, 456)].into();
        assert_eq!(
            check_trades(&[trade(1)], &solution),
            Err(Mismatch::BoughtLess {
                uid: uid(1),
                settled: U256::from(455),
                proposed: U256::from(456),
            })
        );
        let solution = [proposed(1, 999, 455)].into();
        assert_eq!(
            check_trades(&[trade(1)], &solution),
            Err(Mismatch::SoldMore {
                uid: uid(1),
                settled: U256::from(1000),
                proposed: U256::from(999),
            })
        );
        // A signed fee is taken from the user too.
        let mut with_fee = trade(1);
        with_fee.fee_amount = U256::from(1).into();
        assert!(matches!(
            check_trades(&[with_fee], &[proposed(1, 1000, 455)].into()),
            Err(Mismatch::SoldMore { .. })
        ));
    }

    #[test]
    fn signs_the_thresholds_of_the_settled_tokens_only() {
        let [a, b, c] = [1, 2, 3].map(alloy::primitives::Address::repeat_byte);
        let thresholds = [(a, U256::from(10)), (c, U256::from(30))].into();
        assert_eq!(
            sweep_thresholds(&thresholds, &[b, a]),
            [(a, U256::from(10))].into()
        );
    }

    #[test]
    fn needs_decodable_solution_data() {
        let solution =
            |data| Solution::new(0, alloy::primitives::Address::ZERO, HashMap::new(), data);
        assert!(matches!(
            settle_call(&solution(None)),
            Err(Error::MissingSolution)
        ));
        assert!(matches!(
            settle_call(&solution(Some(Bytes::from_static(&[1])))),
            Err(Error::SolutionData(
                buffer_manager::Error::InvalidSolutionData
            ))
        ));
        let data = (
            vec![alloy::primitives::Address::repeat_byte(1)],
            vec![U256::from(1)],
            Vec::<buffer_manager::abi::Trade>::new(),
        );
        let data = Bytes::from(alloy::sol_types::SolValue::abi_encode_params(&data));
        let settle = settle_call(&solution(Some(data.clone()))).unwrap();
        assert_eq!(
            buffer_manager::solution_hash(&settle).unwrap(),
            alloy::primitives::keccak256(&data)
        );
    }
}
