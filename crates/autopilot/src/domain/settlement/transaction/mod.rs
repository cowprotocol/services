use {
    crate::{
        boundary,
        domain::{self, auction::order, blockchain},
    },
    alloy::{eips::BlockId, sol_types::SolCall},
    contracts::{GPv2AllowListAuthentication, GPv2Settlement},
    eth_domain_types as eth,
    std::collections::HashSet,
};

mod tokenized;

/// The following trait allows to implement custom solver authentication logic
/// for transactions.
#[async_trait::async_trait]
pub trait Authenticator {
    /// Determines whether the provided address is an authenticated solver.
    async fn is_valid_solver(
        &self,
        prospective_solver: eth::Address,
        block: BlockId,
    ) -> Result<bool, Error>;
}

#[async_trait::async_trait]
impl Authenticator for GPv2AllowListAuthentication::Instance {
    async fn is_valid_solver(
        &self,
        prospective_solver: eth::Address,
        block: BlockId,
    ) -> Result<bool, Error> {
        // It's technically possible that some time passes between the
        // transaction happening and us indexing it. If the transaction
        // was malicious and the solver got deny listed by the circuit
        // breaker because of it we wouldn't find an eligible caller in
        // the callstack. To avoid this case the underlying call needs
        // to happen on the same block the transaction happened.
        Ok(self
            .isSolver(prospective_solver)
            .block(block)
            .call()
            .await
            .map_err(Error::Authentication)?)
    }
}

/// An on-chain transaction that settled a solution.
#[derive(Debug, Clone)]
pub struct Transaction {
    /// The hash of the transaction.
    pub hash: eth::TxId,
    /// The associated auction id.
    pub auction_id: domain::auction::Id,
    /// The block number of the block that contains the transaction.
    pub block: eth::BlockNo,
    /// The timestamp of the block that contains the transaction.
    pub timestamp: u32,
    /// The gas used by the transaction.
    pub gas: eth::Gas,
    /// The effective gas price of the transaction.
    pub gas_price: eth::EffectiveGasPrice,
    /// The solver (submission address)
    pub solver: eth::Address,
    /// Encoded trades that were settled by the transaction.
    pub trades: Vec<EncodedTrade>,
}

impl Transaction {
    pub async fn try_new(
        transaction: &blockchain::Transaction,
        domain_separator: &eth::DomainSeparator,
        settlement_contract: eth::Address,
        weth: eth::WrappedNativeToken,
        authenticator: &impl Authenticator,
        buffer_manager_wrapper: Option<eth::Address>,
    ) -> Result<Self, Error> {
        // Find trace call to settlement contract
        let (calldata, callers) = find_settlement_trace_and_callers(
            &transaction.trace_calls,
            settlement_contract,
            buffer_manager_wrapper,
        )
        .map(|(trace, path)| (trace.input.clone(), path.clone()))
        // All transactions emitting settlement events should have a /settle call,
        // otherwise it's an execution client bug
        .ok_or(Error::MissingCalldata)?;

        // Find solver (submission address)
        // In cases of solvers using EOA to submit solutions, the address is the
        // sender of the transaction. In cases of solvers using a smart
        // contract to submit solutions, the address is deduced from the
        // calldata.
        //
        // A settlement through the `BufferManagerWrapper` was settled by
        // whoever called the wrapper: the wrapper only settles for callers
        // with its `SOLVER_ROLE` and a matching autopilot authorization, and
        // reverted calls aren't on the path. The solvers aren't on the
        // settlement contract's allow list, but the wrapper is, so the
        // allow list can't tell them apart.
        let block = BlockId::from(transaction.block.0);
        let solver = match wrapper_caller(&callers, buffer_manager_wrapper) {
            Some(solver) => Some(solver),
            None => find_solver_address(authenticator, callers, block).await?,
        };

        /// Number of bytes that may be appended to the calldata to store an
        /// auction id.
        const META_DATA_LEN: usize = 8;

        let (data, metadata) = calldata.0.split_at(
            calldata
                .0
                .len()
                .checked_sub(META_DATA_LEN)
                // should contain at META_DATA_LEN bytes for auction id
                .ok_or(Error::MissingCalldata)?,
        );
        let metadata: Option<[u8; META_DATA_LEN]> = metadata.try_into().ok();
        let auction_id = metadata
            .map(crate::domain::auction::Id::from_be_bytes)
            .ok_or(Error::MissingAuctionId)?;
        Ok(Self {
            hash: transaction.hash,
            auction_id,
            block: transaction.block,
            timestamp: transaction.timestamp,
            gas: transaction.gas,
            gas_price: transaction.gas_price,
            solver: solver.ok_or(Error::MissingSolver)?,
            trades: decode_trades(data, domain_separator, weth)?,
        })
    }
}

/// The trades of a `settle` call (without the auction id the driver appends),
/// with their order uids recovered from the trade data and signature.
pub fn decode_trades(
    data: &[u8],
    domain_separator: &eth::DomainSeparator,
    weth: eth::WrappedNativeToken,
) -> Result<Vec<EncodedTrade>, Error> {
    let GPv2Settlement::GPv2Settlement::settleCall {
        trades: decoded_trades,
        tokens,
        clearingPrices: clearing_prices,
        ..
    } = GPv2Settlement::GPv2Settlement::settleCall::abi_decode(data)?;

    let uniform_tokens = uniform_tokens(&tokens, &decoded_trades)?;
    let mut trades = Vec::with_capacity(decoded_trades.len());
    for trade in decoded_trades {
        let flags = tokenized::TradeFlags(trade.flags);
        let sell_token = lookup(&tokens, trade.sellTokenIndex)?;
        let buy_token = lookup(&tokens, trade.buyTokenIndex)?;
        let uniform_sell_token_index = uniform_tokens.iter().position(|token| *token == sell_token);
        let uniform_buy_token_index = uniform_buy_token_index(uniform_tokens, buy_token, weth);
        let uniform_prices = match uniform_sell_token_index.zip(uniform_buy_token_index) {
            Some((sell, buy)) => Some(ClearingPrices {
                sell: lookup(&clearing_prices, sell)?,
                buy: lookup(&clearing_prices, buy)?,
            }),
            None => None,
        };
        trades.push(EncodedTrade {
            uid: tokenized::order_uid(&trade, sell_token, buy_token, domain_separator)
                .map_err(Error::OrderUidRecover)?,
            sell: eth::Asset {
                token: sell_token.into(),
                amount: trade.sellAmount.into(),
            },
            buy: eth::Asset {
                token: buy_token.into(),
                amount: trade.buyAmount.into(),
            },
            side: flags.side(),
            receiver: trade.receiver.into(),
            valid_to: trade.validTo,
            app_data: domain::auction::order::AppDataHash(trade.appData.into()),
            fee_amount: trade.feeAmount.into(),
            sell_token_balance: flags.sell_token_balance().into(),
            buy_token_balance: flags.buy_token_balance().into(),
            partially_fillable: flags.partially_fillable(),
            signature: (boundary::Signature::from_bytes(
                flags.signing_scheme(),
                trade.signature.as_ref(),
            )
            .map_err(Error::SignatureRecover)?)
            .into(),
            // The settlement contract reads `executedAmount` only
            // for partially fillable orders and fills any other
            // order completely, whatever the field says.
            // https://github.com/cowprotocol/contracts/blob/main/src/contracts/GPv2Settlement.sol#L385-L386
            // https://github.com/cowprotocol/contracts/blob/main/src/contracts/GPv2Settlement.sol#L407-L408
            executed: if flags.partially_fillable() {
                trade.executedAmount
            } else {
                match flags.side() {
                    order::Side::Sell => trade.sellAmount,
                    order::Side::Buy => trade.buyAmount,
                }
            }
            .into(),
            uniform_prices,
            custom_prices: ClearingPrices {
                sell: lookup(&clearing_prices, trade.sellTokenIndex)?,
                buy: lookup(&clearing_prices, trade.buyTokenIndex)?,
            },
        })
    }
    Ok(trades)
}

/// Tokens of the uniform clearing prices, which precede the custom prices the
/// trades point at.
fn uniform_tokens<'a>(
    tokens: &'a [eth::Address],
    trades: &[GPv2Settlement::GPv2Trade::Data],
) -> Result<&'a [eth::Address], Error> {
    let len = trades
        .iter()
        .flat_map(|trade| [trade.sellTokenIndex, trade.buyTokenIndex])
        .min()
        .unwrap_or_default();
    usize::try_from(len)
        .ok()
        .and_then(|len| tokens.get(..len))
        .ok_or(Error::InvalidTradeIndex)
}

/// Returns the item a trade's index points at.
fn lookup<T: Copy>(items: &[T], index: impl TryInto<usize>) -> Result<T, Error> {
    index
        .try_into()
        .ok()
        .and_then(|index| items.get(index))
        .copied()
        .ok_or(Error::InvalidTradeIndex)
}

/// Index of the uniform clearing price of a trade's buy token. The native ETH
/// sentinel only exists as a buy token and is paid out by unwrapping WETH, so
/// ETH and WETH stand in for each other.
fn uniform_buy_token_index(
    uniform_tokens: &[eth::Address],
    buy_token: eth::Address,
    weth: eth::WrappedNativeToken,
) -> Option<usize> {
    let erc20 = |token: eth::Address| eth::TokenAddress::from(token).as_erc20(weth);
    uniform_tokens
        .iter()
        .position(|token| *token == buy_token)
        .or_else(|| {
            uniform_tokens
                .iter()
                .position(|token| erc20(*token) == erc20(buy_token))
        })
}

fn find_settlement_trace_and_callers(
    call_frame: &blockchain::CallFrame,
    settlement_contract: eth::Address,
    buffer_manager_wrapper: Option<eth::Address>,
) -> Option<(&blockchain::CallFrame, Vec<eth::Address>)> {
    // Use a queue (VecDeque) to keep track of frames to process
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((call_frame, vec![call_frame.from]));

    while let Some((call_frame, callers_so_far)) = queue.pop_front() {
        // A reverted call can't have emitted the settlement event and neither
        // can any of its children since their effects got rolled back, too.
        // Its calldata never passed the contract's checks so it's untrusted.
        if call_frame.error.is_some() {
            continue;
        }
        if is_settlement_trace(call_frame, settlement_contract)
            && !is_buffer_manager_transfers(call_frame, buffer_manager_wrapper)
        {
            return Some((call_frame, callers_so_far));
        }
        // Add all nested calls to the queue with the updated caller
        for sub_call in &call_frame.calls {
            let mut new_callers = callers_so_far.clone();
            new_callers.push(sub_call.from);
            queue.push_back((sub_call, new_callers));
        }
    }

    None
}

fn is_settlement_trace(trace: &blockchain::CallFrame, settlement_contract: eth::Address) -> bool {
    let settle_selector = &GPv2Settlement::GPv2Settlement::settleCall::SELECTOR;
    trace.to.unwrap_or_default() == settlement_contract
        && trace.input.0.starts_with(settle_selector)
}

/// Whether `trace` is the `settle` call the `BufferManagerWrapper` makes the
/// transfers its authorization requires with, after the settlement: one with
/// no tokens and no trades, made by the wrapper itself.
fn is_buffer_manager_transfers(
    trace: &blockchain::CallFrame,
    wrapper: Option<eth::Address>,
) -> bool {
    Some(trace.from) == wrapper
        && GPv2Settlement::GPv2Settlement::settleCall::abi_decode(&trace.input.0)
            .is_ok_and(|call| call.tokens.is_empty() && call.trades.is_empty())
}

/// The account that called `wrapper` on the path to the settlement call, if
/// the path goes through it.
fn wrapper_caller(callers: &[eth::Address], wrapper: Option<eth::Address>) -> Option<eth::Address> {
    let position = callers.iter().position(|caller| Some(*caller) == wrapper)?;
    callers.get(position.checked_sub(1)?).copied()
}

async fn find_solver_address(
    authenticator: &impl Authenticator,
    callers: Vec<eth::Address>,
    block: BlockId,
) -> Result<Option<eth::Address>, Error> {
    let mut checked_callers = HashSet::new();
    for caller in &callers {
        if !checked_callers.insert(caller) {
            // skip caller if we already checked it
            continue;
        }

        if authenticator
            .is_valid_solver(caller.0.into(), block)
            .await?
        {
            return Ok(Some(*caller));
        }
    }
    Ok(None)
}

/// Trade containing onchain observable data specific to a settlement
/// transaction.
#[derive(Debug, Clone)]
pub struct EncodedTrade {
    pub uid: domain::OrderUid,
    pub sell: eth::Asset,
    pub buy: eth::Asset,
    pub side: order::Side,
    pub receiver: eth::Receiver,
    pub valid_to: u32,
    pub app_data: order::AppDataHash,
    pub fee_amount: eth::TokenAmount,
    pub sell_token_balance: order::SellTokenSource,
    pub buy_token_balance: order::BuyTokenDestination,
    pub partially_fillable: bool,
    pub signature: order::Signature,
    pub executed: order::TargetAmount,
    /// Uniform prices of the traded tokens, if the settlement lists them. If
    /// not, the trade books no fee, see [`super::Trade::new`].
    pub uniform_prices: Option<ClearingPrices>,
    pub custom_prices: ClearingPrices,
}

#[derive(Debug, Copy, Clone)]
pub struct Prices {
    pub uniform: ClearingPrices,
    /// Adjusted uniform prices to account for fees (gas cost and protocol fees)
    pub custom: ClearingPrices,
}

/// Uniform clearing prices at which the trade was executed.
#[derive(Debug, Clone, Copy)]
pub struct ClearingPrices {
    pub sell: eth::U256,
    pub buy: eth::U256,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("settle calldata must exist for all transactions emitting settlement event")]
    MissingCalldata,
    #[error("solver address must be deductible from calldata")]
    MissingSolver,
    #[error("missing auction id")]
    MissingAuctionId,
    #[error("trade references a token or clearing price that does not exist")]
    InvalidTradeIndex,
    #[error(transparent)]
    Decoding(#[from] alloy::sol_types::Error),
    #[error("failed to recover order uid {0}")]
    OrderUidRecover(tokenized::error::Uid),
    #[error("failed to recover signature {0}")]
    SignatureRecover(#[source] anyhow::Error),
    #[error("failed to check authentication {0}")]
    Authentication(#[source] alloy::contract::Error),
}

#[cfg(test)]
mod tests {
    use {super::*, alloy::primitives::U256};

    #[test]
    fn uniform_buy_token_index_accepts_weth_for_eth() {
        let [a, weth] = [1, 2].map(eth::Address::repeat_byte);
        let eth = *eth::ETH_TOKEN;
        let trade = |sell: u8, buy: u8| GPv2Settlement::GPv2Trade::Data {
            sellTokenIndex: U256::from(sell),
            buyTokenIndex: U256::from(buy),
            ..Default::default()
        };
        let index = |tokens: &[eth::Address], trades: &[GPv2Settlement::GPv2Trade::Data]| {
            uniform_buy_token_index(uniform_tokens(tokens, trades).unwrap(), eth, weth.into())
        };

        // Only WETH has a uniform price, so both ETH buys use it.
        let tokens = [a, weth, a, eth, a, eth];
        let trades = [trade(2, 3), trade(4, 5)];
        assert_eq!(uniform_tokens(&tokens, &trades).unwrap(), [a, weth]);
        assert_eq!(index(&tokens, &trades), Some(1));
        // An explicit uniform ETH price wins over WETH.
        assert_eq!(index(&[a, weth, eth, a, eth], &[trade(3, 4)]), Some(2));
        // No uniform prices at all.
        assert_eq!(index(&[a, eth], &[trade(0, 1)]), None);
    }

    struct AllowAll;

    #[async_trait::async_trait]
    impl Authenticator for AllowAll {
        async fn is_valid_solver(&self, _: eth::Address, _: BlockId) -> Result<bool, Error> {
            Ok(true)
        }
    }

    const SETTLEMENT: eth::Address = eth::Address::repeat_byte(0x90);

    fn settle_calldata(trades: Vec<GPv2Settlement::GPv2Trade::Data>, auction_id: i64) -> String {
        let token = eth::Address::repeat_byte(0x55);
        let mut calldata = GPv2Settlement::GPv2Settlement::settleCall {
            tokens: vec![token, token],
            clearingPrices: vec![U256::ONE],
            trades,
            interactions: Default::default(),
        }
        .abi_encode();
        calldata.extend(auction_id.to_be_bytes());
        alloy::hex::encode_prefixed(calldata)
    }

    /// Trade whose indices the settlement contract rejects: `clearingPrices`
    /// has no entry at index 1.
    fn bad_trade(sell: U256, buy: U256) -> GPv2Settlement::GPv2Trade::Data {
        GPv2Settlement::GPv2Trade::Data {
            sellTokenIndex: sell,
            buyTokenIndex: buy,
            flags: U256::from(0b11 << 5), // pre-sign
            signature: vec![0x77; 20].into(),
            ..Default::default()
        }
    }

    async fn decode(trace: serde_json::Value) -> Result<Transaction, Error> {
        decode_wrapped(trace, None).await
    }

    async fn decode_wrapped(
        trace: serde_json::Value,
        wrapper: Option<eth::Address>,
    ) -> Result<Transaction, Error> {
        let tx = blockchain::Transaction {
            trace_calls: serde_json::from_value(trace).unwrap(),
            ..Default::default()
        };
        Transaction::try_new(
            &tx,
            &eth::DomainSeparator([0; 32]),
            SETTLEMENT,
            eth::Address::repeat_byte(0x44).into(),
            &AllowAll,
            wrapper,
        )
        .await
    }

    #[tokio::test]
    async fn skips_the_buffer_managers_transfers() {
        let [solver, wrapper, next] = [0x22, 0x33, 0x66].map(eth::Address::repeat_byte);
        let transfers = alloy::hex::encode_prefixed(
            GPv2Settlement::GPv2Settlement::settleCall {
                tokens: vec![],
                clearingPrices: vec![],
                trades: vec![],
                interactions: Default::default(),
            }
            .abi_encode(),
        );
        // The wrapper settles through a chained wrapper, then calls `settle`
        // itself for the transfers, which breadth-first comes first.
        let trace = serde_json::json!({
            "from": solver,
            "to": wrapper,
            "input": "0x",
            "calls": [
                {
                    "from": wrapper,
                    "to": next,
                    "input": "0x",
                    "calls": [{
                        "from": next,
                        "to": SETTLEMENT,
                        "input": settle_calldata(vec![], 3),
                    }],
                },
                { "from": wrapper, "to": SETTLEMENT, "input": transfers },
            ],
        });
        let transaction = decode_wrapped(trace.clone(), Some(wrapper)).await.unwrap();
        assert_eq!(transaction.auction_id, 3);
        assert_eq!(transaction.solver, solver);
        // Without the wrapper configured, the transfers call is taken for
        // the settlement.
        assert!(decode(trace).await.is_err());
    }

    #[test]
    fn the_wrappers_caller_is_the_solver() {
        let [submitter, solver, wrapper, other] =
            [0x11, 0x22, 0x33, 0x44].map(eth::Address::repeat_byte);
        // Direct, and through the solver's EIP-7702 delegate.
        assert_eq!(
            wrapper_caller(&[solver, wrapper], Some(wrapper)),
            Some(solver)
        );
        assert_eq!(
            wrapper_caller(&[submitter, solver, wrapper], Some(wrapper)),
            Some(solver)
        );
        // Not through the wrapper, or no wrapper configured: the allow list
        // decides.
        assert_eq!(wrapper_caller(&[solver, other], Some(wrapper)), None);
        assert_eq!(wrapper_caller(&[solver, wrapper], None), None);
        // The wrapper can't be the transaction's sender.
        assert_eq!(wrapper_caller(&[wrapper], Some(wrapper)), None);
    }

    #[tokio::test]
    async fn ignores_reverted_settle_calls() {
        let [eoa, solver, wrapper] = [0x11, 0x22, 0x33].map(eth::Address::repeat_byte);
        let bad = settle_calldata(vec![bad_trade(U256::ONE, U256::ONE)], 1);
        // Shaped like a `callTracer` result of a solver contract making a
        // reverting `settle()` call (which still shows up in the trace) and
        // a successful one nested under a reverted call before the real one.
        let transaction = decode(serde_json::json!({
            "from": eoa,
            "to": solver,
            "input": "0x",
            "calls": [
                {
                    "from": solver,
                    "to": SETTLEMENT,
                    "input": bad,
                    "error": "invalid opcode: INVALID",
                },
                {
                    "from": solver,
                    "to": wrapper,
                    "input": "0x",
                    "error": "execution reverted",
                    "calls": [{ "from": wrapper, "to": SETTLEMENT, "input": bad }],
                },
                {
                    "from": solver,
                    "to": SETTLEMENT,
                    "input": settle_calldata(vec![], 2),
                },
            ],
        }))
        .await
        .unwrap();

        assert_eq!(transaction.auction_id, 2);
        assert!(transaction.trades.is_empty());
    }

    #[tokio::test]
    async fn rejects_out_of_bounds_trade_indices() {
        for trade in [
            // index out of bounds of `tokens`
            bad_trade(U256::from(2), U256::from(2)),
            // index does not fit into `usize`
            bad_trade(U256::MAX, U256::MAX),
            // index out of bounds of `clearingPrices` only
            bad_trade(U256::ZERO, U256::ONE),
        ] {
            let result = decode(serde_json::json!({
                "from": eth::Address::repeat_byte(0x11),
                "to": SETTLEMENT,
                "input": settle_calldata(vec![trade], 1),
            }))
            .await;

            assert!(
                matches!(result, Err(Error::InvalidTradeIndex)),
                "{result:?}"
            );
        }
    }
}
