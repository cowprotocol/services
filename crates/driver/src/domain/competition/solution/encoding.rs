use {
    super::{error::Math, interaction::Liquidity, settlement, slippage, trade::ClearingPrices},
    crate::{
        domain::{
            self,
            competition::{
                self,
                auction,
                order::{self, Partial},
            },
            liquidity,
        },
        infra::{self, solver::ManageNativeToken},
    },
    allowance::Allowance,
    alloy::primitives::{Address, Bytes, FixedBytes, U256},
    contracts::{FlashLoanRouter::LoanRequest, WETH9},
    eth_domain_types::{self as eth, Ether, allowance},
    itertools::Itertools,
    num::Zero,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid interaction: {0:?}")]
    InvalidInteractionExecution(Box<competition::solution::interaction::Liquidity>),
    #[error("invalid clearing price: {0:?}")]
    InvalidClearingPrice(eth::TokenAddress),
    #[error(transparent)]
    Math(#[from] Math),
    // TODO: remove when contracts are deployed everywhere
    #[error("flashloan support disabled")]
    FlashloanSupportDisabled,
    #[error("both wrappers and flashloans cannot be encoded in the same auction")]
    FlashloanWrappersIncompatible,
    #[error("could not encode the buffer manager calls: {0}")]
    BufferManager(#[from] buffer_manager::Error),
    #[error("the autopilot sent no buffer manager authorization to settle with")]
    MissingBufferManagerAuthorization,
    #[error("the autopilot's buffer manager authorization is for another solution or solver")]
    BufferManagerAuthorizationMismatch,
}

/// Settling through the solver-trampoline `BufferManagerWrapper`.
#[derive(Debug, Clone, Copy)]
pub struct BufferManagerCall<'a> {
    pub contract: &'a infra::blockchain::contracts::BufferManager,
    /// The wrapper data the autopilot signed for this settlement. `None` to
    /// simulate: the settlement is then authorized with the stand-in key
    /// simulations override the wrapper's signer to.
    pub authorization: Option<&'a Bytes>,
}

#[expect(clippy::too_many_arguments)]
pub fn tx(
    auction_id: auction::Id,
    native_prices: &auction::Prices,
    solution: &super::Solution,
    contracts: &infra::blockchain::Contracts,
    approvals: impl Iterator<Item = eth::allowance::Approval>,
    internalization: settlement::Internalization,
    solver_native_token: ManageNativeToken,
    deadline_to_enforce: Option<eth::BlockNo>,
    buffer_manager: Option<BufferManagerCall<'_>>,
) -> Result<eth::Tx, Error> {
    let mut tokens = Vec::with_capacity(solution.prices.len() + (solution.trades().len() * 2));
    let mut clearing_prices =
        Vec::with_capacity(solution.prices.len() + (solution.trades().len() * 2));
    let mut trades: Vec<Trade> = Vec::with_capacity(solution.trades().len());
    let mut pre_interactions = deadline_to_enforce
        .map(|deadline| deadline_check_interaction(contracts.deadline_check(), deadline))
        .into_iter()
        .chain(solution.pre_interactions.iter().cloned())
        .collect::<Vec<_>>();

    let mut interactions =
        Vec::with_capacity(approvals.size_hint().0 + solution.interactions().len());
    let mut post_interactions = solution.post_interactions.clone();
    let mut native_unwrap = eth::TokenAmount(eth::U256::ZERO);
    // The protocol fee of each trade, in the token the settlement contract
    // keeps it in.
    let mut protocol_fees = Vec::with_capacity(solution.trades().len());
    // Native ETH bought by users is unwrapped from WETH, so the settlement
    // contract pays it, and keeps the fees on it, in WETH.
    let weth = eth::TokenAddress::from(*contracts.weth().address());
    let settled_token = |token: eth::TokenAddress| {
        if token == eth::ETH_TOKEN && solver_native_token.insert_unwraps {
            weth
        } else {
            token
        }
    };

    // Encode uniform clearing price vector
    for (token, amount) in solution
        .clearing_prices()
        .into_iter()
        .sorted_by_cached_key(|(token, _amount)| *token)
    {
        tokens.push(token.into());
        clearing_prices.push(amount);
    }

    // Encode trades with custom clearing prices
    for trade in solution.trades() {
        let (price, mut trade) = match trade {
            super::Trade::Fulfillment(trade) => {
                pre_interactions.extend(trade.order().pre_interactions.clone());
                post_interactions.extend(trade.order().post_interactions.clone());

                let uniform_prices = ClearingPrices {
                    sell: solution
                        .clearing_price(trade.order().sell.token)
                        .ok_or(Error::InvalidClearingPrice(trade.order().sell.token))?,
                    buy: solution
                        .clearing_price(trade.order().buy.token)
                        .ok_or(Error::InvalidClearingPrice(trade.order().buy.token))?,
                };

                // Account for the WETH unwrap if necessary
                if trade.order().buy.token == eth::ETH_TOKEN {
                    native_unwrap += trade.buy_amount(&uniform_prices)?;
                }

                let custom_prices = trade.custom_prices(&uniform_prices)?;
                let surplus_token = match trade.order().side {
                    order::Side::Sell => trade.order().buy.token,
                    order::Side::Buy => trade.order().sell.token,
                };
                protocol_fees.push((settled_token(surplus_token), trade.protocol_fee().0));
                (
                    Price {
                        sell_token: trade.order().sell.token.into(),
                        sell_price: custom_prices.sell,
                        buy_token: trade.order().buy.token.into(),
                        buy_price: custom_prices.buy,
                    },
                    Trade {
                        // indices are set below
                        sell_token_index: Default::default(),
                        buy_token_index: Default::default(),
                        receiver: eth::Address::from(*trade.order().receiver.raw_bytes()),
                        sell_amount: trade.order().sell.amount.into(),
                        buy_amount: trade.order().buy.amount.into(),
                        valid_to: trade.order().valid_to.into(),
                        app_data: trade.order().app_data.hash().0.0.into(),
                        fee_amount: eth::U256::ZERO,
                        flags: Flags {
                            side: trade.order().side,
                            partially_fillable: matches!(
                                trade.order().partial,
                                Partial::Yes { .. }
                            ),
                            signing_scheme: trade.order().signature.scheme,
                            sell_token_balance: trade.order().sell_token_balance,
                            buy_token_balance: trade.order().buy_token_balance,
                        },
                        executed_amount: match trade.order().side {
                            order::Side::Sell => trade.executed().0 + trade.network_fee().0,
                            order::Side::Buy => trade.executed().into(),
                        },
                        signature: codec::signature(&trade.order().signature),
                    },
                )
            }
            super::Trade::Jit(trade) => {
                (
                    Price {
                        // Jit orders are matched at limit price, so the sell
                        // token is worth buy.amount and vice versa
                        sell_token: trade.order().sell.token.into(),
                        sell_price: trade.order().buy.amount.into(),
                        buy_token: trade.order().buy.token.into(),
                        buy_price: trade.order().sell.amount.into(),
                    },
                    Trade {
                        // indices are set below
                        sell_token_index: Default::default(),
                        buy_token_index: Default::default(),
                        receiver: eth::Address::from(*trade.order().receiver.raw_bytes()),
                        sell_amount: trade.order().sell.amount.into(),
                        buy_amount: trade.order().buy.amount.into(),
                        valid_to: trade.order().valid_to.into(),
                        app_data: trade.order().app_data.0.0.into(),
                        fee_amount: eth::U256::ZERO,
                        flags: Flags {
                            side: trade.order().side,
                            partially_fillable: matches!(
                                trade.order().partially_fillable(),
                                order::Partial::Yes { .. }
                            ),
                            signing_scheme: trade.order().signature.scheme,
                            sell_token_balance: trade.order().sell_token_balance,
                            buy_token_balance: trade.order().buy_token_balance,
                        },
                        executed_amount: trade.executed().into(),
                        signature: codec::signature(&trade.order().signature),
                    },
                )
            }
        };
        tokens.push(price.sell_token);
        tokens.push(price.buy_token);
        clearing_prices.push(price.sell_price);
        clearing_prices.push(price.buy_price);

        trade.sell_token_index = U256::from(tokens.len() - 2);
        trade.buy_token_index = U256::from(tokens.len() - 1);

        trades.push(trade);
    }

    // Encode allowances
    for approval in approvals {
        interactions.push(approve(&approval.0))
    }

    // Encode interactions
    let slippage = slippage::Parameters {
        relative: solution.solver().slippage().relative.clone(),
        max: solution.solver().slippage().absolute.map(Ether::into),
        // TODO configure min slippage
        min: None,
        prices: native_prices.clone(),
    };

    // With the buffer manager, the swaps run in the solver's trampoline and
    // pay and receive there.
    let trampoline = buffer_manager.map(|buffer_manager| {
        buffer_manager
            .contract
            .trampoline_of(solution.solver().address())
    });
    let swapper = trampoline.unwrap_or(*contracts.settlement().address());
    for interaction in solution.interactions() {
        if matches!(internalization, settlement::Internalization::Enable)
            && interaction.internalize()
        {
            continue;
        }

        interactions.push(match interaction {
            competition::solution::Interaction::Custom(interaction) => domain::Interaction {
                value: interaction.value,
                target: interaction.target.into(),
                call_data: interaction.call_data.clone(),
            },
            competition::solution::Interaction::Liquidity(liquidity) => {
                liquidity_interaction(liquidity, &slippage, &swapper)?
            }
        })
    }

    // Move the solver's swaps (and their approvals) into its trampoline, and
    // move only the amounts the trades fix between it and the settlement
    // contract, see `buffer_manager_flows`.
    if let (Some(buffer_manager), Some(trampoline)) = (buffer_manager, trampoline) {
        let calls = buffer_manager_flows(
            &tokens,
            &clearing_prices,
            &trades,
            &protocol_fees,
            settled_token,
        )?
        .calls(trampoline, buffer_manager.contract.fee_recipient)?;
        let interaction = |call: buffer_manager::Call| domain::Interaction {
            target: call.target,
            value: call.value.into(),
            call_data: call.call_data,
        };
        let swaps = std::mem::take(&mut interactions);
        interactions.extend(calls.to_trampoline.into_iter().map(interaction));
        if !swaps.is_empty() {
            interactions.push(interaction(buffer_manager::execute(
                trampoline,
                swaps.into_iter().map(|swap| buffer_manager::Call {
                    target: swap.target,
                    value: swap.value.0,
                    call_data: swap.call_data,
                }),
            )));
        }
        interactions.extend(calls.from_trampoline.into_iter().map(interaction));
        post_interactions.extend(calls.fees.into_iter().map(interaction));
    }

    // Encode WETH unwrap. With the buffer manager, the settlement contract
    // unwraps the WETH it pulled from the trampoline for the native ETH
    // buyers.
    if !native_unwrap.0.is_zero() && solver_native_token.insert_unwraps {
        interactions.push(unwrap(native_unwrap, contracts.weth()));
    }

    // Encode the base settlement calldata
    let mut settle_calldata = contracts
        .settlement()
        .settle(
            tokens,
            clearing_prices,
            trades.iter().map(codec::trade).collect(),
            [
                pre_interactions.iter().map(codec::interaction).collect(),
                interactions.iter().map(codec::interaction).collect(),
                post_interactions.iter().map(codec::interaction).collect(),
            ],
        )
        .calldata()
        .to_vec();

    // Append auction ID to settlement calldata
    settle_calldata.extend(auction_id.to_be_bytes());
    let has_flashloans = !solution.flashloans.is_empty();
    // The buffer manager checks that the solver calls it, so it goes first:
    // the orders' own wrappers run inside it.
    let buffer_manager = buffer_manager
        .map(|buffer_manager| {
            buffer_manager_wrapper(
                buffer_manager,
                &settle_calldata,
                solution.solver().address(),
                auction_id,
            )
        })
        .transpose()?;
    let wrappers: Vec<_> = buffer_manager
        .into_iter()
        .chain(solution.wrappers.iter().cloned())
        .collect();
    let has_wrappers = !wrappers.is_empty();

    let (to, calldata) = if has_flashloans && has_wrappers {
        return Err(Error::FlashloanWrappersIncompatible);
    } else if has_flashloans {
        encode_flashloan_settlement(solution, contracts, settle_calldata)?
    } else if has_wrappers {
        simulator::encoding::encode_wrapper_settlement(&wrappers, settle_calldata.into())
            .expect("wrappers is not empty")
    } else {
        (*contracts.settlement().address(), settle_calldata.into())
    };

    Ok(eth::Tx {
        from: solution.solver().address(),
        to,
        input: calldata,
        value: Ether::zero(),
        access_list: Default::default(),
    })
}

/// What a settlement's trades move in and out of the settlement contract,
/// exactly as the settlement contract executes them, and the protocol fees it
/// keeps. The clearing prices fix all of it, so these are the only amounts
/// that cross between the settlement contract and the trampoline: the swaps
/// run in the trampoline, so whatever they actually return stays there.
/// Native ETH buyers are paid in WETH that the settlement contract unwraps
/// (`settled_token`).
fn buffer_manager_flows(
    tokens: &[eth::Address],
    clearing_prices: &[eth::U256],
    trades: &[Trade],
    protocol_fees: &[(eth::TokenAddress, eth::U256)],
    settled_token: impl Fn(eth::TokenAddress) -> eth::TokenAddress,
) -> Result<buffer_manager::Flows, Error> {
    let mut flows = buffer_manager::Flows::default();
    let index = |index: eth::U256| usize::try_from(index).unwrap_or(usize::MAX);
    for trade in trades {
        let (sell, buy) = (index(trade.sell_token_index), index(trade.buy_token_index));
        let (sold, bought) = buffer_manager::TradeExecution {
            sell_order: trade.flags.side == order::Side::Sell,
            partially_fillable: trade.flags.partially_fillable,
            sell_amount: trade.sell_amount,
            buy_amount: trade.buy_amount,
            fee_amount: trade.fee_amount,
            executed_amount: trade.executed_amount,
            // Indices point into the vectors built alongside the trades.
            sell_price: clearing_prices[sell],
            buy_price: clearing_prices[buy],
        }
        .transfers()?;
        flows.add_in(tokens[sell], sold)?;
        flows.add_out(*settled_token(tokens[buy].into()), bought)?;
    }
    for (token, fee) in protocol_fees {
        if !fee.is_zero() {
            flows.add_protocol_fee(**token, *fee)?;
        }
    }
    Ok(flows)
}

/// The buffer manager wrapper's call for a settlement: with the autopilot's
/// authorization if there is one, which must be for this settlement's
/// solution and solver, or else with a stand-in for simulations.
fn buffer_manager_wrapper(
    buffer_manager: BufferManagerCall<'_>,
    settle_calldata: &[u8],
    solver: eth::Address,
    auction_id: auction::Id,
) -> Result<simulator::encoding::WrapperCall, Error> {
    let solution_hash = buffer_manager::solution_hash(settle_calldata)?;
    let data = match buffer_manager.authorization {
        Some(authorization) => {
            let signed = buffer_manager::decode_wrapper_data(authorization)?;
            if signed.solutionHash != solution_hash || signed.solver != solver {
                return Err(Error::BufferManagerAuthorizationMismatch);
            }
            authorization.clone()
        }
        None => buffer_manager::simulation_wrapper_data(
            &buffer_manager::authorization(
                solver,
                // Auction ids are never negative.
                u64::try_from(auction_id.0).unwrap_or_default(),
                // Simulations run in the current block; the autopilot signs
                // the submission deadline.
                U256::MAX,
                solution_hash,
            ),
            &buffer_manager.contract.domain,
        ),
    };
    Ok(simulator::encoding::WrapperCall {
        address: buffer_manager.contract.address,
        data,
    })
}

/// Encodes a settlement transaction that uses flashloans.
///
/// Takes the base settlement calldata and wraps it in a flashLoanAndSettle call
/// to the flashloan router contract.
///
/// Returns (router_address, flashloan_calldata)
fn encode_flashloan_settlement(
    solution: &super::Solution,
    contracts: &infra::blockchain::Contracts,
    settle_calldata: Vec<u8>,
) -> Result<(eth::Address, Bytes), Error> {
    // Get flashloan router contract
    let router = contracts
        .flashloan_router()
        .ok_or(Error::FlashloanSupportDisabled)?;

    // Convert flashloans to LoanRequest format
    let flashloans = solution
        .flashloans
        .values()
        .map(|flashloan| LoanRequest::Data {
            amount: flashloan.amount,
            borrower: flashloan.protocol_adapter,
            lender: flashloan.liquidity_provider,
            token: flashloan.token,
        })
        .collect();

    // Wrap settlement in flashLoanAndSettle call
    let calldata = router
        .flashLoanAndSettle(flashloans, settle_calldata.into())
        .calldata()
        .to_vec();

    Ok((*router.address(), calldata.into()))
}

pub fn liquidity_interaction(
    liquidity: &Liquidity,
    slippage: &slippage::Parameters,
    settlement_contract: &Address,
) -> Result<domain::Interaction, Error> {
    let (input, output) = slippage.apply_to(&slippage::Interaction {
        input: liquidity.input,
        output: liquidity.output,
    })?;

    match liquidity.liquidity.kind.clone() {
        liquidity::Kind::UniswapV2(pool) => pool.swap(&input, &output, settlement_contract).ok(),
        liquidity::Kind::UniswapV3(pool) => pool.swap(&input, &output, settlement_contract).ok(),
        liquidity::Kind::BalancerV2Stable(pool) => {
            pool.swap(&input, &output, settlement_contract).ok()
        }
        liquidity::Kind::BalancerV2Weighted(pool) => {
            pool.swap(&input, &output, settlement_contract).ok()
        }
        liquidity::Kind::Swapr(pool) => pool.swap(&input, &output, settlement_contract).ok(),
        liquidity::Kind::ZeroEx(limit_order) => limit_order.to_interaction(&input).ok(),
    }
    .ok_or(Error::InvalidInteractionExecution(Box::new(
        liquidity.clone(),
    )))
}

pub fn approve(allowance: &Allowance) -> domain::Interaction {
    let selector = hex_literal::hex!("095ea7b3");
    let amount: [_; 32] = allowance.amount.to_be_bytes();
    domain::Interaction {
        target: allowance.token.0.into(),
        value: Ether::zero(),
        // selector (4 bytes) + spender (20 byte address padded to 32 bytes) +
        // amount (32 bytes)
        call_data: [
            selector.as_slice(),
            [0; 12].as_slice(),
            allowance.spender.as_slice(),
            &amount,
        ]
        .concat()
        .into(),
    }
}

fn unwrap(amount: eth::TokenAmount, weth: &WETH9::Instance) -> domain::Interaction {
    domain::Interaction {
        target: *weth.address(),
        value: Ether::zero(),
        call_data: weth.withdraw(amount.0).calldata().to_vec().into(),
    }
}

/// Builds a direct call to `DeadlineCheck.checkDeadline(deadline)`. The
/// call must be added as the first pre-interaction of the settlement so
/// that it reverts the whole batch when included past the deadline.
///
/// This intentionally does **not** go through `HooksTrampoline` — the
/// trampoline swallows reverts of user hooks, but we need the settlement
/// itself to revert.
fn deadline_check_interaction(
    contract: &contracts::support::DeadlineCheck::Instance,
    deadline: eth::BlockNo,
) -> domain::Interaction {
    domain::Interaction {
        target: *contract.address(),
        value: Ether::zero(),
        call_data: contract
            .checkDeadline(U256::from(deadline.0))
            .calldata()
            .clone(),
    }
}

struct Trade {
    sell_token_index: eth::U256,
    buy_token_index: eth::U256,
    receiver: eth::Address,
    sell_amount: eth::U256,
    buy_amount: eth::U256,
    valid_to: u32,
    app_data: FixedBytes<32>,
    fee_amount: eth::U256,
    flags: Flags,
    executed_amount: eth::U256,
    signature: Bytes,
}

struct Price {
    sell_token: eth::Address,
    sell_price: eth::U256,
    buy_token: eth::Address,
    buy_price: eth::U256,
}

struct Flags {
    side: order::Side,
    partially_fillable: bool,
    signing_scheme: order::signature::Scheme,
    sell_token_balance: order::SellTokenBalance,
    buy_token_balance: order::BuyTokenBalance,
}

pub mod codec {
    use {
        crate::domain::{self, competition::order},
        alloy::primitives::{Bytes, U256},
        contracts::GPv2Settlement,
        eth_domain_types as eth,
    };

    pub(super) fn trade(trade: &super::Trade) -> GPv2Settlement::GPv2Trade::Data {
        GPv2Settlement::GPv2Trade::Data {
            sellTokenIndex: trade.sell_token_index,
            buyTokenIndex: trade.buy_token_index,
            receiver: trade.receiver,
            sellAmount: trade.sell_amount,
            buyAmount: trade.buy_amount,
            validTo: trade.valid_to,
            appData: trade.app_data.0.into(),
            feeAmount: trade.fee_amount,
            flags: flags(&trade.flags),
            executedAmount: trade.executed_amount,
            signature: trade.signature.0.clone().into(),
        }
    }

    // cf. https://github.com/cowprotocol/contracts/blob/v1.5.0/src/contracts/libraries/GPv2Trade.sol#L58
    fn flags(flags: &super::Flags) -> eth::U256 {
        let mut result = 0u8;
        // The kind is encoded as 1 bit in position 0.
        result |= match flags.side {
            order::Side::Sell => 0b0,
            order::Side::Buy => 0b1,
        };
        // The order fill kind is encoded as 1 bit in position 1.
        result |= (flags.partially_fillable as u8) << 1;
        // The order sell token balance is encoded as 2 bits in position 2.
        result |= match flags.sell_token_balance {
            order::SellTokenBalance::Erc20 => 0b00,
            order::SellTokenBalance::External => 0b10,
            order::SellTokenBalance::Internal => 0b11,
        } << 2;
        // The order buy token balance is encoded as 1 bit in position 4.
        result |= match flags.buy_token_balance {
            order::BuyTokenBalance::Erc20 => 0b0,
            order::BuyTokenBalance::Internal => 0b1,
        } << 4;
        // The signing scheme is encoded as a 2 bits in position 5.
        result |= match flags.signing_scheme {
            order::signature::Scheme::Eip712 => 0b00,
            order::signature::Scheme::EthSign => 0b01,
            order::signature::Scheme::Eip1271 => 0b10,
            order::signature::Scheme::PreSign => 0b11,
        } << 5;
        U256::from(result)
    }

    pub(super) fn interaction(
        interaction: &domain::Interaction,
    ) -> GPv2Settlement::GPv2Interaction::Data {
        GPv2Settlement::GPv2Interaction::Data {
            target: interaction.target,
            value: interaction.value.0,
            callData: interaction.call_data.0.clone().into(),
        }
    }

    pub fn signature(signature: &order::Signature) -> Bytes {
        match signature.scheme {
            order::signature::Scheme::Eip712 | order::signature::Scheme::EthSign => {
                signature.data.clone()
            }
            order::signature::Scheme::Eip1271 => [signature.signer.as_slice(), &signature.data]
                .concat()
                .into(),
            order::signature::Scheme::PreSign => signature.signer.to_vec().into(),
        }
    }
}

#[cfg(test)]
mod test {
    use {super::*, alloy::primitives::address, hex_literal::hex};

    #[test]
    fn test_approve() {
        let allowance = Allowance {
            token: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2").into(),
            spender: address!("000000000022D473030F116dDEE9F6B43aC78BA3"),
            amount: alloy::primitives::U256::MAX,
        };
        let interaction = approve(&allowance);
        assert_eq!(
            interaction.target,
            address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
        );
        assert_eq!(
            interaction.call_data.as_ref(),
            hex!(
                "095ea7b3000000000000000000000000000000000022d473030f116ddee9f6b43ac78ba3ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            )
        );
    }

    /// A fill-or-kill trade of `sell_amount` for `buy_amount`, pointing at
    /// the prices at `sell` and `buy`.
    fn trade(side: order::Side, sell: u64, buy: u64, sell_amount: u64, buy_amount: u64) -> Trade {
        Trade {
            sell_token_index: U256::from(sell),
            buy_token_index: U256::from(buy),
            receiver: Address::ZERO,
            sell_amount: U256::from(sell_amount),
            buy_amount: U256::from(buy_amount),
            valid_to: 0,
            app_data: Default::default(),
            fee_amount: U256::ZERO,
            flags: Flags {
                side,
                partially_fillable: false,
                signing_scheme: order::signature::Scheme::PreSign,
                sell_token_balance: order::SellTokenBalance::Erc20,
                buy_token_balance: order::BuyTokenBalance::Erc20,
            },
            executed_amount: U256::ZERO,
            signature: Default::default(),
        }
    }

    #[test]
    fn buffer_manager_flows_are_fixed_by_the_trades() {
        let [a, b, weth, trampoline, recipient] =
            [0xaa, 0xbb, 0xcc, 0x71, 0xfe].map(Address::repeat_byte);
        // Custom prices, as the driver encodes them: a sell of 1000 A for 455
        // B, and a buy of 10 ETH for 20 A.
        let tokens = [a, b, a, *eth::ETH_TOKEN];
        let prices = [455, 1000, 10, 20].map(U256::from);
        let trades = [
            trade(order::Side::Sell, 0, 1, 1000, 400),
            trade(order::Side::Buy, 2, 3, 30, 10),
        ];
        // 3 B of fee on the sell order.
        let fees = [(b.into(), U256::from(3))];
        let settled_token = |token: eth::TokenAddress| {
            if token == eth::ETH_TOKEN {
                weth.into()
            } else {
                token
            }
        };

        let calls = buffer_manager_flows(&tokens, &prices, &trades, &fees, settled_token)
            .unwrap()
            .calls(trampoline, recipient)
            .unwrap();

        let pay = |token, amount: u64| buffer_manager::Call {
            target: trampoline,
            value: U256::ZERO,
            call_data: alloy::sol_types::SolCall::abi_encode(&buffer_manager::abi::payCall {
                token,
                amount: U256::from(amount),
            })
            .into(),
        };
        let transfer = |token, to, amount: u64| buffer_manager::Call {
            target: token,
            value: U256::ZERO,
            call_data: alloy::sol_types::SolCall::abi_encode(&buffer_manager::abi::transferCall {
                to,
                amount: U256::from(amount),
            })
            .into(),
        };
        // All 1020 A the users sell go to the trampoline, to swap there.
        assert_eq!(calls.to_trampoline, [transfer(a, trampoline, 1020)]);
        // The users' 455 B and the 3 B fee, and the WETH the settlement
        // contract unwraps for the ETH buyer, come from the trampoline.
        assert_eq!(calls.from_trampoline, [pay(b, 458), pay(weth, 10)]);
        assert_eq!(calls.fees, [transfer(b, recipient, 3)]);
    }

    #[test]
    fn buffer_manager_wrapper_checks_the_autopilot_authorization() {
        let solver = Address::repeat_byte(0x50);
        let contract = infra::blockchain::contracts::BufferManager {
            address: Address::repeat_byte(0x99),
            domain: buffer_manager::domain(1, Address::repeat_byte(0x99)),
            trampoline_implementation: Address::repeat_byte(0x98),
            fee_recipient: Address::repeat_byte(0xfe),
        };
        let mut settle = alloy::sol_types::SolCall::abi_encode(&buffer_manager::abi::settleCall {
            tokens: vec![Address::repeat_byte(1)],
            clearingPrices: vec![U256::from(1)],
            trades: vec![],
            interactions: Default::default(),
        });
        settle.extend(7i64.to_be_bytes());
        let hash = buffer_manager::solution_hash(&settle).unwrap();
        let wrapper = |authorization: Option<&Bytes>| {
            buffer_manager_wrapper(
                BufferManagerCall {
                    contract: &contract,
                    authorization,
                },
                &settle,
                solver,
                auction::Id(7),
            )
        };

        // Simulations sign a stand-in for this solution and solver.
        let simulated = wrapper(None).unwrap();
        assert_eq!(simulated.address, contract.address);
        assert_eq!(
            buffer_manager::decode_wrapper_data(&simulated.data).unwrap(),
            buffer_manager::authorization(solver, 7, U256::MAX, hash)
        );

        // The autopilot's authorization goes through as it is, if it is for
        // this solution and solver.
        let signed = |solver, hash| {
            buffer_manager::simulation_wrapper_data(
                &buffer_manager::authorization(solver, 7, U256::from(100), hash),
                &contract.domain,
            )
        };
        let authorization = signed(solver, hash);
        assert_eq!(wrapper(Some(&authorization)).unwrap().data, authorization);
        for other in [
            signed(Address::repeat_byte(0x51), hash),
            signed(solver, alloy::primitives::B256::ZERO),
        ] {
            assert!(matches!(
                wrapper(Some(&other)),
                Err(Error::BufferManagerAuthorizationMismatch)
            ));
        }
        assert!(matches!(
            wrapper(Some(&Bytes::from_static(&[1]))),
            Err(Error::BufferManager(
                buffer_manager::Error::InvalidWrapperData
            ))
        ));
    }
}
