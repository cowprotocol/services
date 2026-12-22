//! The backend side of the solver-trampoline `BufferManagerWrapper`.
//!
//! Every settlement goes through the wrapper, which only checks an
//! autopilot-signed [`abi::SettlementAuthorization`]: the solver, the auction,
//! a deadline, and the hash of the solution (the `settle` call's tokens,
//! clearing prices and trades, everything but the interactions, see
//! [`solution_hash`]).
//!
//! The wrapper doesn't look at balances. Whatever the settlement contract
//! holds is open to any authorized settlement, so each solver keeps its buffer
//! in its own `SolverTrampoline` ([`trampoline_of`]). A settlement runs its
//! swaps there ([`execute`]), with the trampoline's funds and their output
//! sent there, and only moves the amounts its trades fix between the
//! settlement contract and the trampoline ([`Flows::calls`]): what users sell
//! in, what they buy and the protocol fees out. Whatever the swaps return
//! beyond that stays the solver's.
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

/// The wrapper's types, and the calls a settlement makes to move funds.
pub mod abi {
    alloy_sol_types::sol! {
        #[derive(Debug, PartialEq, Eq)]
        struct SettlementAuthorization {
            address solver;
            uint256 auctionId;
            uint256 deadline;
            bytes32 solutionHash;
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

        /// The implementation every trampoline the wrapper deploys is a
        /// clone of.
        function TRAMPOLINE_IMPLEMENTATION() returns (address);

        /// `SolverTrampoline.pay`: sends `amount` of `token` from the
        /// trampoline to the settlement contract, during its solver's
        /// settlement only.
        function pay(address token, uint256 amount);

        /// ERC-20 `transfer`.
        function transfer(address to, uint256 amount) returns (bool);

        /// A call `SolverTrampoline.execute` makes.
        #[derive(Debug, PartialEq, Eq)]
        struct TrampolineCall {
            address target;
            uint256 value;
            bytes callData;
        }

        /// `SolverTrampoline.execute`: makes `calls` from the trampoline,
        /// callable by the settlement contract during its solver's
        /// settlement only.
        function execute(TrampolineCall[] calls) payable returns (bytes[] results);
    }
}

/// The address GPv2 and the trampoline use for native ETH.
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
/// `solution_hash` in auction `auction_id`, up to block `deadline`.
pub fn authorization(
    solver: Address,
    auction_id: u64,
    deadline: U256,
    solution_hash: B256,
) -> abi::SettlementAuthorization {
    abi::SettlementAuthorization {
        solver,
        auctionId: U256::from(auction_id),
        deadline,
        solutionHash: solution_hash,
    }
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

/// The address of `solver`'s trampoline, deployed or not: the wrapper's
/// `trampolineOf`. Trampolines are OpenZeppelin `Clones` of `implementation`
/// (the wrapper's `TRAMPOLINE_IMPLEMENTATION`) with the solver as immutable
/// argument, deployed by the wrapper with `CREATE2` and a zero salt.
pub fn trampoline_of(wrapper: Address, implementation: Address, solver: Address) -> Address {
    // `Clones._cloneCodeWithImmutableArgs`, with 20 bytes of arguments.
    let mut code = Vec::with_capacity(100);
    code.push(0x61);
    code.extend_from_slice(&(20u16 + 0x2d).to_be_bytes());
    code.extend_from_slice(&alloy_primitives::hex!(
        "3d81600a3d39f3363d3d373d3d3d363d73"
    ));
    code.extend_from_slice(implementation.as_slice());
    code.extend_from_slice(&alloy_primitives::hex!("5af43d82803e903d91602b57fd5bf3"));
    code.extend_from_slice(solver.as_slice());
    wrapper.create2(B256::ZERO, keccak256(&code))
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

/// The funds a settlement moves in and out of the settlement contract, per
/// token, and the protocol fees it owes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Flows(BTreeMap<Address, Flow>);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Flow {
    into_settlement: U256,
    out_of_settlement: U256,
    protocol_fee: U256,
}

/// A call the settlement contract makes, as an interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub target: Address,
    pub value: U256,
    pub call_data: Bytes,
}

/// The calls that move a settlement's fixed amounts between the settlement
/// contract and the solver's trampoline, and pay the protocol fees.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BufferCalls {
    /// Send what users sell beyond what the settlement pays out in the same
    /// token to the trampoline. Run before the swaps (`execute`).
    pub to_trampoline: Vec<Call>,
    /// Pull what users buy beyond what they sell in the same token, fees
    /// included, from the trampoline. Run after the swaps.
    pub from_trampoline: Vec<Call>,
    /// Pay the protocol fees. Run after the users are paid.
    pub fees: Vec<Call>,
}

impl Flows {
    /// `amount` of `token` comes into the settlement contract.
    pub fn add_in(&mut self, token: Address, amount: U256) -> Result<(), Error> {
        let flow = self.0.entry(token).or_default();
        flow.into_settlement = checked_add(flow.into_settlement, amount)?;
        Ok(())
    }

    /// `amount` of `token` leaves the settlement contract.
    pub fn add_out(&mut self, token: Address, amount: U256) -> Result<(), Error> {
        let flow = self.0.entry(token).or_default();
        flow.out_of_settlement = checked_add(flow.out_of_settlement, amount)?;
        Ok(())
    }

    /// The settlement owes `amount` of `token` as protocol fee.
    pub fn add_protocol_fee(&mut self, token: Address, amount: U256) -> Result<(), Error> {
        let flow = self.0.entry(token).or_default();
        flow.protocol_fee = checked_add(flow.protocol_fee, amount)?;
        Ok(())
    }

    /// The calls that settle these flows with `trampoline`'s funds and send
    /// the protocol fees to `fee_recipient`, in token order. For each token
    /// the settlement contract must end up with what leaves it plus the fee:
    /// whatever comes in beyond that goes to the trampoline, whatever it is
    /// short of comes from the trampoline.
    pub fn calls(&self, trampoline: Address, fee_recipient: Address) -> Result<BufferCalls, Error> {
        let mut calls = BufferCalls::default();
        for (token, flow) in &self.0 {
            let needed = checked_add(flow.out_of_settlement, flow.protocol_fee)?;
            if flow.into_settlement > needed {
                calls
                    .to_trampoline
                    .push(send(*token, trampoline, flow.into_settlement - needed));
            }
            if needed > flow.into_settlement {
                calls.from_trampoline.push(Call {
                    target: trampoline,
                    value: U256::ZERO,
                    call_data: abi::payCall {
                        token: *token,
                        amount: needed - flow.into_settlement,
                    }
                    .abi_encode()
                    .into(),
                });
            }
            if !flow.protocol_fee.is_zero() {
                calls
                    .fees
                    .push(send(*token, fee_recipient, flow.protocol_fee));
            }
        }
        Ok(calls)
    }
}

/// The call that has `trampoline` make `calls`, such as a settlement's swaps
/// and the approvals they need.
pub fn execute(trampoline: Address, calls: impl IntoIterator<Item = Call>) -> Call {
    Call {
        target: trampoline,
        value: U256::ZERO,
        call_data: abi::executeCall {
            calls: calls
                .into_iter()
                .map(|call| abi::TrampolineCall {
                    target: call.target,
                    value: call.value,
                    callData: call.call_data,
                })
                .collect(),
        }
        .abi_encode()
        .into(),
    }
}

fn checked_add(a: U256, b: U256) -> Result<U256, Error> {
    a.checked_add(b).ok_or(Error::Overflow)
}

/// A call that sends `amount` of `token` from the settlement contract to `to`.
fn send(token: Address, to: Address, amount: U256) -> Call {
    if token == NATIVE_TOKEN {
        Call {
            target: to,
            value: amount,
            call_data: Bytes::new(),
        }
    } else {
        Call {
            target: token,
            value: U256::ZERO,
            call_data: abi::transferCall { to, amount }.abi_encode().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy_primitives::{address, b256, hex},
    };

    // From a forge script against the wrapper in the solver-trampoline branch
    // of the buffer-manager-bundle repository, on chain 1.
    const WRAPPER: Address = address!("5aAdFB43eF8dAF45DD80F4676345b7676f1D70e3");
    const IMPLEMENTATION: Address = address!("d9003177dC465aAA89e20678675dca7FA5f5CAD5");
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
                            deadline,bytes32 solutionHash)";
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

    #[test]
    fn digest_matches_the_wrapper() {
        let authorization = authorization(SOLVER, 7, U256::from(100), SOLUTION_HASH);
        assert_eq!(
            authorization.eip712_signing_hash(&domain(1, WRAPPER)),
            b256!("cb69ad7903e3af08fcf44fd6e08b9d32f46d6d0757c161dee83222fdead65b9a")
        );
    }

    #[test]
    fn trampoline_address_matches_the_wrapper() {
        assert_eq!(
            trampoline_of(WRAPPER, IMPLEMENTATION, SOLVER),
            address!("47Dd53cd37C3AbC24681D9D75C0BE641D402064A")
        );
    }

    #[tokio::test]
    async fn wrapper_data_decodes_and_recovers_the_signer() {
        let authorization = authorization(SOLVER, 7, U256::from(100), SOLUTION_HASH);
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
        let authorization = authorization(Address::ZERO, 0, U256::MAX, B256::ZERO);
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

    #[test]
    fn flows_move_only_the_fixed_amounts() {
        let [a, b, c, trampoline, recipient] =
            [0xa1, 0xb2, 0xc3, 0x71, 0xfe].map(Address::repeat_byte);
        let u = U256::from;
        let mut flows = Flows::default();
        // A: users sell 100, buy 60, 10 fee: 30 to the trampoline.
        flows.add_in(a, u(100)).unwrap();
        flows.add_out(a, u(60)).unwrap();
        flows.add_protocol_fee(a, u(10)).unwrap();
        // B: users buy 50, sell 20: 30 from the trampoline.
        flows.add_out(b, u(50)).unwrap();
        flows.add_in(b, u(20)).unwrap();
        // ETH: a fee and nothing in: the fee comes from the trampoline.
        flows.add_protocol_fee(NATIVE_TOKEN, u(5)).unwrap();
        // C: balanced, a CoW between users: no calls.
        flows.add_in(c, u(7)).unwrap();
        flows.add_out(c, u(7)).unwrap();

        let calls = flows.calls(trampoline, recipient).unwrap();
        let pay = |token, amount: u64| Call {
            target: trampoline,
            value: U256::ZERO,
            call_data: abi::payCall {
                token,
                amount: u(amount),
            }
            .abi_encode()
            .into(),
        };
        let transfer = |token, to, amount: u64| Call {
            target: token,
            value: U256::ZERO,
            call_data: abi::transferCall {
                to,
                amount: u(amount),
            }
            .abi_encode()
            .into(),
        };
        assert_eq!(calls.to_trampoline, [transfer(a, trampoline, 30)]);
        assert_eq!(calls.from_trampoline, [pay(b, 30), pay(NATIVE_TOKEN, 5)]);
        assert_eq!(
            calls.fees,
            [
                transfer(a, recipient, 10),
                Call {
                    target: recipient,
                    value: u(5),
                    call_data: Bytes::new(),
                },
            ]
        );
        assert_eq!(
            calls.from_trampoline[0].call_data[..4],
            keccak256("pay(address,uint256)")[..4]
        );
    }

    #[test]
    fn execute_encodes_the_trampolines_calls() {
        let trampoline = Address::repeat_byte(0x71);
        let swap = Call {
            target: Address::repeat_byte(0x99),
            value: U256::from(3),
            call_data: Bytes::from_static(&[1, 2]),
        };
        let call = execute(trampoline, [swap.clone()]);
        assert_eq!(call.target, trampoline);
        assert_eq!(call.value, U256::ZERO);
        assert_eq!(
            call.call_data[..4],
            keccak256("execute((address,uint256,bytes)[])")[..4]
        );
        let decoded = abi::executeCall::abi_decode(&call.call_data).unwrap();
        assert_eq!(
            decoded.calls,
            [abi::TrampolineCall {
                target: swap.target,
                value: swap.value,
                callData: swap.call_data,
            }]
        );
    }

    #[test]
    fn flows_reject_overflow() {
        let mut flows = Flows::default();
        flows.add_in(Address::ZERO, U256::MAX).unwrap();
        assert_eq!(
            flows.add_in(Address::ZERO, U256::from(1)),
            Err(Error::Overflow)
        );
        flows.add_out(Address::ZERO, U256::MAX).unwrap();
        flows
            .add_protocol_fee(Address::ZERO, U256::from(1))
            .unwrap();
        assert_eq!(
            flows.calls(Address::ZERO, Address::ZERO),
            Err(Error::Overflow)
        );
    }
}
