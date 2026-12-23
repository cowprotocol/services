//! The backend side of the signed-transfers `BufferManagerWrapper`.
//!
//! Every settlement goes through the wrapper, which checks an
//! autopilot-signed [`abi::SettlementAuthorization`]: the solver, the auction,
//! a deadline, the hash of the solution (the `settle` call's tokens, clearing
//! prices and trades, everything but the interactions, see
//! [`solution_hash`]), and the transfers out of the settlement contract the
//! wrapper must make after the settlement.
//!
//! The transfers send the settlement's protocol fees to CoW's fee recipient,
//! so fees leave the settlement contract as they are earned. The solver picks
//! the tokens it leaves its fees in, so the driver reports them with its bid
//! ([`fee_totals`]), and the autopilot signs them as transfers
//! ([`fee_transfers`]). The swaps run in the settlement contract as they do
//! without the wrapper.
//!
//! The autopilot signs authorizations with [`sign`]. The driver simulates
//! with [`simulation_wrapper_data`], signed by [`simulation_signer`], with the
//! wrapper's signer overridden to it ([`AUTOPILOT_SIGNER_SLOT`]).

pub use alloy_sol_types::Eip712Domain;
use {
    alloy_primitives::{Address, B256, Bytes, U256, keccak256},
    alloy_signer::{Signature, Signer, SignerSync},
    alloy_signer_local::PrivateKeySigner,
    alloy_sol_types::{SolCall, SolStruct, SolValue, eip712_domain},
    std::collections::BTreeMap,
};

/// The wrapper's types, and the calls it is reached through.
pub mod abi {
    alloy_sol_types::sol! {
        /// A transfer out of the settlement contract: `amount` of `token`
        /// (or native ETH, [`NATIVE_TOKEN`](super::NATIVE_TOKEN)) to
        /// `receiver`.
        #[derive(Debug, PartialEq, Eq)]
        struct Transfer {
            address token;
            address receiver;
            uint256 amount;
        }

        #[derive(Debug, PartialEq, Eq)]
        struct SettlementAuthorization {
            address solver;
            uint256 auctionId;
            uint256 deadline;
            bytes32 solutionHash;
            Transfer[] transfers;
        }

        #[derive(Debug, PartialEq, Eq)]
        struct Trade {
            uint256 sellTokenIndex;
            uint256 buyTokenIndex;
            address receiver;
            uint256 sellAmount;
            uint256 buyAmount;
            uint32 validTo;
            bytes32 appData;
            uint256 feeAmount;
            uint256 flags;
            uint256 executedAmount;
            bytes signature;
        }

        #[derive(Debug, PartialEq, Eq)]
        struct Interaction {
            address target;
            uint256 value;
            bytes callData;
        }

        /// GPv2Settlement's `settle`.
        function settle(
            address[] tokens,
            uint256[] clearingPrices,
            Trade[] trades,
            Interaction[][3] interactions
        );

        /// The wrapper's entry point.
        function wrappedSettle(bytes settleData, bytes chainedWrapperData) returns (bytes4);
    }
}

/// The address the wrapper uses for native ETH.
pub const NATIVE_TOKEN: Address =
    alloy_primitives::address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

/// The storage slot of the wrapper's `autopilotSigner`, from `forge inspect
/// BufferManagerWrapper storageLayout`. Simulations override it to
/// [`simulation_signer`].
pub const AUTOPILOT_SIGNER_SLOT: B256 = B256::with_last_byte(5);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("not a call to settle or wrappedSettle")]
    NotASettlement,
    #[error("the settle call does not decode")]
    InvalidSettleData,
    #[error("the wrapper data does not decode")]
    InvalidWrapperData,
    #[error("the solution data does not decode")]
    InvalidSolutionData,
    #[error("an amount overflowed")]
    Overflow,
    #[error("a clearing price or limit amount is zero")]
    DivisionByZero,
}

/// The wrapper's EIP-712 domain.
pub fn domain(chain_id: u64, wrapper: Address) -> Eip712Domain {
    eip712_domain! {
        name: "BufferManagerWrapper",
        version: "1",
        chain_id: chain_id,
        verifying_contract: wrapper,
    }
}

/// The solution hash an authorization commits to, as the wrapper's
/// `solutionHash` computes it: `keccak256(abi.encode(tokens, clearingPrices,
/// trades))` of a `settle` call. Bytes after the call, such as the auction id
/// the driver appends, are ignored.
pub fn solution_hash(settle_data: &[u8]) -> Result<B256, Error> {
    Ok(keccak256(solution_data(settle_data)?))
}

/// The solution a `settle` call commits to, which [`solution_hash`] hashes:
/// `abi.encode(tokens, clearingPrices, trades)`. The driver sends it with
/// each solution it proposes, so the autopilot can check and sign the winner
/// without asking for its calldata.
pub fn solution_data(settle_data: &[u8]) -> Result<Bytes, Error> {
    let call = decode_settle(settle_data)?;
    Ok((call.tokens, call.clearingPrices, call.trades)
        .abi_encode_params()
        .into())
}

/// The `settle` call, without interactions, of solution data from
/// [`solution_data`].
pub fn decode_solution_data(data: &[u8]) -> Result<abi::settleCall, Error> {
    let (tokens, clearing_prices, trades) =
        <(Vec<Address>, Vec<U256>, Vec<abi::Trade>)>::abi_decode_params(data)
            .map_err(|_| Error::InvalidSolutionData)?;
    Ok(abi::settleCall {
        tokens,
        clearingPrices: clearing_prices,
        trades,
        interactions: Default::default(),
    })
}

/// Decodes a `settle` call. Bytes after the call are ignored.
pub fn decode_settle(settle_data: &[u8]) -> Result<abi::settleCall, Error> {
    if !settle_data.starts_with(&abi::settleCall::SELECTOR) {
        return Err(Error::NotASettlement);
    }
    abi::settleCall::abi_decode(settle_data).map_err(|_| Error::InvalidSettleData)
}

/// The `settle` call in a settlement transaction's input: the input itself if
/// it calls `settle`, or the settle data if it calls `wrappedSettle`.
pub fn settle_data(input: &[u8]) -> Result<Bytes, Error> {
    if input.starts_with(&abi::settleCall::SELECTOR) {
        return Ok(Bytes::copy_from_slice(input));
    }
    if input.starts_with(&abi::wrappedSettleCall::SELECTOR) {
        return abi::wrappedSettleCall::abi_decode(input)
            .map(|call| call.settleData)
            .map_err(|_| Error::NotASettlement);
    }
    Err(Error::NotASettlement)
}

/// The authorization for `solver` to settle the solution with
/// `solution_hash` in auction `auction_id`, up to block `deadline`, and then
/// make `transfers` out of the settlement contract.
pub fn authorization(
    solver: Address,
    auction_id: u64,
    deadline: U256,
    solution_hash: B256,
    transfers: Vec<abi::Transfer>,
) -> abi::SettlementAuthorization {
    abi::SettlementAuthorization {
        solver,
        auctionId: U256::from(auction_id),
        deadline,
        solutionHash: solution_hash,
        transfers,
    }
}

/// The protocol fees a settlement leaves in the settlement contract, as
/// (token, amount): one per token, in token order, without zero amounts.
pub fn fee_totals(
    fees: impl IntoIterator<Item = (Address, U256)>,
) -> Result<Vec<(Address, U256)>, Error> {
    let mut totals = BTreeMap::<Address, U256>::new();
    for (token, amount) in fees {
        let total = totals.entry(token).or_default();
        *total = total.checked_add(amount).ok_or(Error::Overflow)?;
    }
    Ok(totals
        .into_iter()
        .filter(|(_, amount)| !amount.is_zero())
        .collect())
}

/// The transfers that send `fees` (from [`fee_totals`]) to `receiver`.
pub fn fee_transfers(fees: &[(Address, U256)], receiver: Address) -> Vec<abi::Transfer> {
    fees.iter()
        .map(|(token, amount)| abi::Transfer {
            token: *token,
            receiver,
            amount: *amount,
        })
        .collect()
}

/// Signs `authorization` with `signer` and encodes it as the wrapper's data:
/// `abi.encode(authorization, signature)`.
pub async fn sign(
    authorization: &abi::SettlementAuthorization,
    domain: &Eip712Domain,
    signer: &(impl Signer + ?Sized),
) -> alloy_signer::Result<Bytes> {
    let signature = signer
        .sign_hash(&authorization.eip712_signing_hash(domain))
        .await?;
    Ok(wrapper_data(authorization, &signature))
}

/// The authorization in wrapper data from [`sign`].
pub fn decode_wrapper_data(data: &[u8]) -> Result<abi::SettlementAuthorization, Error> {
    <(abi::SettlementAuthorization, Bytes)>::abi_decode_params(data)
        .map(|(authorization, _)| authorization)
        .map_err(|_| Error::InvalidWrapperData)
}

/// The key simulations sign with. It is public on purpose: the wrapper only
/// accepts it when a simulation overrides `autopilotSigner` to its address.
pub fn simulation_signer() -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&keccak256("BufferManagerWrapper simulation signer"))
        .expect("hash is a valid private key")
}

/// The wrapper data for simulating `authorization`, signed by
/// [`simulation_signer`].
pub fn simulation_wrapper_data(
    authorization: &abi::SettlementAuthorization,
    domain: &Eip712Domain,
) -> Bytes {
    let signature = simulation_signer()
        .sign_hash_sync(&authorization.eip712_signing_hash(domain))
        .expect("local signing can't fail");
    wrapper_data(authorization, &signature)
}

/// The value of [`AUTOPILOT_SIGNER_SLOT`] that makes the wrapper accept
/// [`simulation_wrapper_data`].
pub fn simulation_signer_slot_value() -> B256 {
    simulation_signer().address().into_word()
}

fn wrapper_data(authorization: &abi::SettlementAuthorization, signature: &Signature) -> Bytes {
    (
        authorization.clone(),
        Bytes::copy_from_slice(&signature.as_bytes()),
    )
        .abi_encode_params()
        .into()
}

/// A trade as the settlement contract executes it.
#[derive(Debug, Clone, Copy)]
pub struct TradeExecution {
    pub sell_order: bool,
    pub partially_fillable: bool,
    pub sell_amount: U256,
    pub buy_amount: U256,
    pub fee_amount: U256,
    pub executed_amount: U256,
    /// The clearing prices the trade points at.
    pub sell_price: U256,
    pub buy_price: U256,
}

impl TradeExecution {
    /// What the settlement contract takes from the user (sell token,
    /// including the signed fee) and sends to them (buy token), as
    /// `GPv2Settlement.computeTradeExecution` computes it.
    pub fn transfers(&self) -> Result<(U256, U256), Error> {
        if self.sell_price.is_zero() || self.buy_price.is_zero() {
            return Err(Error::DivisionByZero);
        }
        let mul = |a: U256, b: U256| a.checked_mul(b).ok_or(Error::Overflow);
        let (limit, executed) = match (self.sell_order, self.partially_fillable) {
            (true, true) => (self.sell_amount, self.executed_amount),
            (true, false) => (self.sell_amount, self.sell_amount),
            (false, true) => (self.buy_amount, self.executed_amount),
            (false, false) => (self.buy_amount, self.buy_amount),
        };
        let fee = if self.partially_fillable {
            mul(self.fee_amount, executed)?
                .checked_div(limit)
                .ok_or(Error::DivisionByZero)?
        } else {
            self.fee_amount
        };
        let (sold, bought) = if self.sell_order {
            let product = mul(executed, self.sell_price)?;
            (executed, product.div_ceil(self.buy_price))
        } else {
            (mul(executed, self.buy_price)? / self.sell_price, executed)
        };
        Ok((sold.checked_add(fee).ok_or(Error::Overflow)?, bought))
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy_primitives::{address, b256, hex},
    };

    // From a forge test against the wrapper in the signed-transfers branch of
    // the buffer-manager-bundle repository, on chain 1.
    const WRAPPER: Address = address!("5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f");
    const FEE_RECIPIENT: Address = address!("0000000000000000000000000000000000000fee");
    const SOLVER: Address = address!("000000000000000000000000000000000000abcd");
    /// `abi.encodeCall(settle, ...)` of one trade and one interaction.
    const SETTLE_DATA: &str = "13d79a0b000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000e0000000000000000000000000000000000000000000000000000000000000014000000000000000000000000000000000000000000000000000000000000003200000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000111100000000000000000000000000000000000000000000000000000000000022220000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000300000000000000000000000000000000000000000000000000000000000000070000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000333300000000000000000000000000000000000000000000000000000000000003e8000000000000000000000000000000000000000000000000000000000000019000000000000000000000000000000000000000000000000000000000ffffffff00000000000000000000000000000000000000000000000000000000000000aa0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000004000000000000000000000000000000000000000000000000000000000000003e8000000000000000000000000000000000000000000000000000000000000016000000000000000000000000000000000000000000000000000000000000000140000000000000000000000000000000000004444000000000000000000000000000000000000000000000000000000000000000000000000000000000000006000000000000000000000000000000000000000000000000000000000000000800000000000000000000000000000000000000000000000000000000000000160000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000555500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000060000000000000000000000000000000000000000000000000000000000000000401020304000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
    const SOLUTION_HASH: B256 =
        b256!("02d0623516197a420488f68029d4af4a893bc02494a036a60666feacc6bf6d78");

    fn settle_data() -> Vec<u8> {
        hex::decode(SETTLE_DATA).unwrap()
    }

    #[test]
    fn type_hash_matches_the_wrapper() {
        // `SETTLEMENT_AUTHORIZATION_TYPE_HASH` in BufferManagerWrapper.sol.
        let wrapper_type = "SettlementAuthorization(address solver,uint256 auctionId,uint256 \
                            deadline,bytes32 solutionHash,Transfer[] transfers)Transfer(address \
                            token,address receiver,uint256 amount)";
        assert_eq!(
            abi::SettlementAuthorization::eip712_encode_type(),
            wrapper_type
        );
    }

    #[test]
    fn solution_hash_matches_the_wrapper() {
        let mut data = settle_data();
        assert_eq!(solution_hash(&data), Ok(SOLUTION_HASH));
        // The driver appends the auction id.
        data.extend(7u64.to_be_bytes());
        assert_eq!(solution_hash(&data), Ok(SOLUTION_HASH));
    }

    #[test]
    fn solution_hash_ignores_the_interactions() {
        let mut call = decode_settle(&settle_data()).unwrap();
        call.interactions[2].push(abi::Interaction {
            target: Address::repeat_byte(9),
            value: U256::from(1),
            callData: Bytes::new(),
        });
        assert_eq!(solution_hash(&call.abi_encode()), Ok(SOLUTION_HASH));
        call.clearingPrices[0] += U256::from(1);
        assert_ne!(solution_hash(&call.abi_encode()), Ok(SOLUTION_HASH));
    }

    #[test]
    fn solution_data_decodes_to_the_same_solution() {
        let data = solution_data(&settle_data()).unwrap();
        assert_eq!(keccak256(&data), SOLUTION_HASH);
        let call = decode_solution_data(&data).unwrap();
        assert!(call.interactions.iter().all(Vec::is_empty));
        assert_eq!(solution_hash(&call.abi_encode()), Ok(SOLUTION_HASH));
        assert_eq!(
            decode_solution_data(&[1, 2, 3]).err(),
            Some(Error::InvalidSolutionData)
        );
    }

    #[test]
    fn solution_hash_rejects_other_calls() {
        assert_eq!(solution_hash(&[1, 2, 3]), Err(Error::NotASettlement));
        let mut truncated = settle_data();
        truncated.truncate(100);
        assert_eq!(solution_hash(&truncated), Err(Error::InvalidSettleData));
    }

    #[test]
    fn settle_data_unwraps_the_wrapper() {
        let settle = Bytes::from(settle_data());
        assert_eq!(super::settle_data(&settle), Ok(settle.clone()));
        let wrapped = abi::wrappedSettleCall {
            settleData: settle.clone(),
            chainedWrapperData: Bytes::from_static(&[0, 1, 2]),
        }
        .abi_encode();
        assert_eq!(super::settle_data(&wrapped), Ok(settle));
        assert_eq!(super::settle_data(&[0; 4]), Err(Error::NotASettlement));
    }

    fn fees() -> Vec<(Address, U256)> {
        vec![
            (
                address!("0000000000000000000000000000000000001111"),
                U256::from(1000),
            ),
            (
                address!("0000000000000000000000000000000000002222"),
                U256::from(2000),
            ),
        ]
    }

    #[test]
    fn digest_matches_the_wrapper() {
        let domain = domain(1, WRAPPER);
        let digest = |transfers| {
            authorization(SOLVER, 7, U256::from(100), SOLUTION_HASH, transfers)
                .eip712_signing_hash(&domain)
        };
        assert_eq!(
            digest(fee_transfers(&fees(), FEE_RECIPIENT)),
            b256!("99f07712e8c1b4e1fe60ffe3c5732f1c1f592a9b980600e8050060c2401fd2db")
        );
        assert_eq!(
            digest(vec![]),
            b256!("d243fd3ab140a4763811ce54d57ade2e0fa78da61e0214c7c4c0e3e2a6881a75")
        );
    }

    #[test]
    fn fees_are_totalled_per_token() {
        let [a, b, c] = [0xa1, 0xb2, 0xc3].map(Address::repeat_byte);
        let u = U256::from;
        assert_eq!(
            fee_totals([(b, u(3)), (a, u(5)), (b, u(4)), (c, u(0))]),
            Ok(vec![(a, u(5)), (b, u(7))])
        );
        assert_eq!(fee_totals([]), Ok(vec![]));
        assert_eq!(
            fee_totals([(a, U256::MAX), (a, u(1))]),
            Err(Error::Overflow)
        );
        assert_eq!(
            fee_transfers(&[(a, u(5))], FEE_RECIPIENT),
            [abi::Transfer {
                token: a,
                receiver: FEE_RECIPIENT,
                amount: u(5),
            }]
        );
    }

    #[tokio::test]
    async fn wrapper_data_decodes_and_recovers_the_signer() {
        let authorization = authorization(
            SOLVER,
            7,
            U256::from(100),
            SOLUTION_HASH,
            fee_transfers(&fees(), FEE_RECIPIENT),
        );
        let domain = domain(1, WRAPPER);
        let signer = PrivateKeySigner::random();
        let data = sign(&authorization, &domain, &signer).await.unwrap();

        assert_eq!(decode_wrapper_data(&data), Ok(authorization.clone()));
        let (_, signature) =
            <(abi::SettlementAuthorization, Bytes)>::abi_decode_params(&data).unwrap();
        let signature = Signature::try_from(signature.as_ref()).unwrap();
        assert_eq!(signature.as_bytes()[64], 27 + u8::from(signature.v()));
        assert_eq!(
            signature
                .recover_address_from_prehash(&authorization.eip712_signing_hash(&domain))
                .unwrap(),
            signer.address()
        );
        assert_eq!(decode_wrapper_data(&[1]), Err(Error::InvalidWrapperData));
    }

    #[test]
    fn simulation_data_is_signed_by_the_simulation_signer() {
        let authorization = authorization(Address::ZERO, 0, U256::MAX, B256::ZERO, vec![]);
        let domain = domain(1, WRAPPER);
        let data = simulation_wrapper_data(&authorization, &domain);
        let (_, signature) =
            <(abi::SettlementAuthorization, Bytes)>::abi_decode_params(&data).unwrap();
        let signature = Signature::try_from(signature.as_ref()).unwrap();
        let signer = signature
            .recover_address_from_prehash(&authorization.eip712_signing_hash(&domain))
            .unwrap();
        assert_eq!(signer.into_word(), simulation_signer_slot_value());
    }

    fn execution(sell_order: bool, partially_fillable: bool) -> TradeExecution {
        TradeExecution {
            sell_order,
            partially_fillable,
            sell_amount: U256::from(1000),
            buy_amount: U256::from(400),
            fee_amount: U256::from(10),
            executed_amount: U256::from(500),
            sell_price: U256::from(3),
            buy_price: U256::from(7),
        }
    }

    #[test]
    fn trade_transfers_follow_the_settlement_contract() {
        let u = U256::from;
        // Sell order, filled: 1000 * 3 / 7 = 428.57, rounded up for the user.
        assert_eq!(execution(true, false).transfers(), Ok((u(1010), u(429))));
        // Half filled: half the fee.
        assert_eq!(execution(true, true).transfers(), Ok((u(505), u(215))));
        // Buy order, filled: 400 * 7 / 3 = 933.33, rounded down for the user.
        assert_eq!(execution(false, false).transfers(), Ok((u(943), u(400))));
        // 500 of 400 bought: the settlement contract would revert on the
        // limit; the transfers just scale.
        assert_eq!(execution(false, true).transfers(), Ok((u(1178), u(500))));
        let free = TradeExecution {
            buy_price: U256::ZERO,
            ..execution(true, false)
        };
        assert_eq!(free.transfers(), Err(Error::DivisionByZero));
    }
}
