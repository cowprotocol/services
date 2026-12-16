//! Settlement authorizations for the `BufferManagerWrapper`.
//!
//! Every settlement goes through the wrapper, which needs an
//! autopilot-signed [`abi::SettlementAuthorization`] in its wrapper data: the
//! solver, auction, deadline, every traded order's fee policies, and the
//! native prices the protocol fee is valued at. The autopilot builds and signs
//! one for each winner with [`authorization`] and [`sign`]. The driver builds
//! the same authorization to simulate solutions, signed by
//! [`simulation_signer`], with the wrapper's signer overridden to it
//! ([`AUTOPILOT_SIGNER_SLOT`]).

pub use alloy_sol_types::Eip712Domain;
use {
    alloy_primitives::{Address, B256, Bytes, U256, keccak256},
    alloy_signer::{Signature, Signer, SignerSync},
    alloy_signer_local::PrivateKeySigner,
    alloy_sol_types::{SolStruct, SolValue, eip712_domain},
    chain_types::{Amount, MathError, MathResult},
    protocol_fees::{FeePolicy, Side},
    std::collections::BTreeMap,
};

/// The wrapper's EIP-712 types.
pub mod abi {
    alloy_sol_types::sol! {
        #[derive(Debug, PartialEq, Eq)]
        struct FeePolicy {
            uint8 kind;
            uint256 surplusFactor;
            uint256 volumeFactor;
            uint256 quoteSellAmount;
            uint256 quoteBuyAmount;
            uint256 quoteFeeAmount;
        }

        #[derive(Debug, PartialEq, Eq)]
        struct OrderFees {
            bytes32 orderDigest;
            FeePolicy[] policies;
        }

        #[derive(Debug, PartialEq, Eq)]
        struct SettlementAuthorization {
            address solver;
            uint256 auctionId;
            uint256 deadline;
            OrderFees[] orderFees;
            address[] priceTokens;
            uint256[] nativePrices;
        }
    }
}

/// The token GPv2 uses for native ETH bought by orders. The wrapper reads its
/// balance as ETH.
pub const NATIVE_TOKEN: Address =
    alloy_primitives::address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

/// The storage slot of the wrapper's `autopilotSigner`, from `forge inspect
/// BufferManagerWrapper storageLayout`. Simulations override it to
/// [`simulation_signer`].
pub const AUTOPILOT_SIGNER_SLOT: B256 = B256::with_last_byte(5);

/// An order traded by a settlement, as the wrapper needs to know it.
pub struct TradedOrder {
    /// The first 32 bytes of the order UID: the order's EIP-712 hash.
    pub digest: B256,
    pub side: Side,
    /// The order's fee policies, in the order the autopilot applies them.
    /// Empty for orders without fees, such as JIT orders.
    pub policies: Vec<FeePolicy>,
}

impl TradedOrder {
    /// The order with UID `uid`.
    pub fn new(uid: &[u8; 56], side: Side, policies: Vec<FeePolicy>) -> Self {
        Self {
            digest: B256::from_slice(&uid[..32]),
            side,
            policies,
        }
    }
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

/// The authorization for `solver` to settle `orders` in auction `auction_id`
/// up to block `deadline`, with the fee valued at `prices` (native prices, as
/// in the auction). Every order the settlement trades must be in `orders`,
/// including JIT orders, or the wrapper reverts.
pub fn authorization(
    solver: Address,
    auction_id: u64,
    deadline: U256,
    orders: impl IntoIterator<Item = TradedOrder>,
    prices: impl IntoIterator<Item = (Address, U256)>,
) -> MathResult<abi::SettlementAuthorization> {
    // Sorted and deduplicated, so the same inputs always sign the same data.
    let orders: BTreeMap<_, _> = orders
        .into_iter()
        .map(|order| (order.digest, order))
        .collect();
    let prices: BTreeMap<_, _> = prices.into_iter().collect();
    Ok(abi::SettlementAuthorization {
        solver,
        auctionId: U256::from(auction_id),
        deadline,
        orderFees: orders
            .into_values()
            .map(|order| {
                Ok(abi::OrderFees {
                    orderDigest: order.digest,
                    policies: order
                        .policies
                        .iter()
                        .map(|policy| fee_policy(policy, order.side))
                        .collect::<MathResult<_>>()?,
                })
            })
            .collect::<MathResult<_>>()?,
        priceTokens: prices.keys().copied().collect(),
        nativePrices: prices.into_values().collect(),
    })
}

/// The native prices of `tokens` for an authorization: `price` of each token,
/// with WETH's price for [`NATIVE_TOKEN`] if it has none of its own. Tokens
/// without a price are left out (they can't cover protocol fees).
pub fn native_prices(
    tokens: impl IntoIterator<Item = Address>,
    weth: Address,
    price: impl Fn(Address) -> Option<U256>,
) -> Vec<(Address, U256)> {
    tokens
        .into_iter()
        .filter_map(|token| {
            let native =
                price(token).or_else(|| (token == NATIVE_TOKEN).then(|| price(weth))?)?;
            Some((token, native))
        })
        .collect()
}

/// A policy with the factors the driver applies to settled amounts, times
/// 1e18. See `docs/CowProtocolFees.md` in the wrapper's repository.
fn fee_policy(policy: &FeePolicy, side: Side) -> MathResult<abi::FeePolicy> {
    let surplus = |factor: f64| scaled(factor / (1.0 - factor));
    let volume = |factor: f64| match side {
        Side::Sell => scaled(factor / (1.0 - factor)),
        Side::Buy => scaled(factor / (1.0 + factor)),
    };
    Ok(match policy {
        FeePolicy::Surplus {
            factor,
            max_volume_factor,
        } => abi::FeePolicy {
            kind: 0,
            surplusFactor: surplus(*factor)?,
            volumeFactor: volume(*max_volume_factor)?,
            quoteSellAmount: U256::ZERO,
            quoteBuyAmount: U256::ZERO,
            quoteFeeAmount: U256::ZERO,
        },
        FeePolicy::PriceImprovement {
            factor,
            max_volume_factor,
            quote,
        } => abi::FeePolicy {
            kind: 1,
            surplusFactor: surplus(*factor)?,
            volumeFactor: volume(*max_volume_factor)?,
            quoteSellAmount: quote.sell_amount,
            quoteBuyAmount: quote.buy_amount,
            quoteFeeAmount: quote.fee,
        },
        FeePolicy::Volume { factor } => abi::FeePolicy {
            kind: 2,
            surplusFactor: U256::ZERO,
            volumeFactor: volume(*factor)?,
            quoteSellAmount: U256::ZERO,
            quoteBuyAmount: U256::ZERO,
            quoteFeeAmount: U256::ZERO,
        },
    })
}

/// `factor` times 1e18, truncated, as the driver's `try_mul_f64` computes it.
fn scaled(factor: f64) -> MathResult<U256> {
    if !factor.is_finite() {
        return Err(MathError::Overflow);
    }
    U256::from(10u64).pow(U256::from(18u64)).try_mul_f64(factor)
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

#[cfg(test)]
mod tests {
    use {super::*, alloy_sol_types::SolType};

    #[test]
    fn type_hash_matches_the_wrapper() {
        // `SETTLEMENT_AUTHORIZATION_TYPE_HASH` in BufferManagerWrapper.sol.
        let wrapper_type = "SettlementAuthorization(address solver,uint256 auctionId,uint256 \
                            deadline,OrderFees[] orderFees,address[] priceTokens,uint256[] \
                            nativePrices)FeePolicy(uint8 kind,uint256 surplusFactor,uint256 \
                            volumeFactor,uint256 quoteSellAmount,uint256 quoteBuyAmount,uint256 \
                            quoteFeeAmount)OrderFees(bytes32 orderDigest,FeePolicy[] policies)";
        assert_eq!(
            abi::SettlementAuthorization::eip712_encode_type(),
            wrapper_type
        );
        assert_eq!(
            abi::SettlementAuthorization {
                solver: Address::ZERO,
                auctionId: U256::ZERO,
                deadline: U256::ZERO,
                orderFees: vec![],
                priceTokens: vec![],
                nativePrices: vec![],
            }
            .eip712_type_hash(),
            keccak256(wrapper_type)
        );
    }

    #[test]
    fn builds_sorted_authorization_with_adjusted_factors() {
        let order = |byte: u8, side, policies| TradedOrder {
            digest: B256::repeat_byte(byte),
            side,
            policies,
        };
        let authorization = authorization(
            Address::repeat_byte(1),
            7,
            U256::from(100),
            [
                order(
                    2,
                    Side::Sell,
                    vec![
                        FeePolicy::Surplus {
                            factor: 0.5,
                            max_volume_factor: 0.01,
                        },
                        FeePolicy::Volume { factor: 0.1 },
                    ],
                ),
                order(1, Side::Buy, vec![FeePolicy::Volume { factor: 0.1 }]),
                order(3, Side::Sell, vec![]),
            ],
            [
                (Address::repeat_byte(9), U256::from(2)),
                (Address::repeat_byte(8), U256::from(1)),
            ],
        )
        .unwrap();

        let digests: Vec<_> = authorization
            .orderFees
            .iter()
            .map(|fees| fees.orderDigest)
            .collect();
        assert_eq!(
            digests,
            [1, 2, 3].map(B256::repeat_byte).to_vec(),
            "sorted by digest"
        );
        // Buy order: 0.1 / 1.1, in f64 (the exact fraction would end in 909).
        assert_eq!(
            authorization.orderFees[0].policies[0].volumeFactor,
            U256::from(90_909_090_909_090_912u64)
        );
        // Sell order: 0.5 / 0.5 of the surplus, capped at 0.01 / 0.99 of the
        // volume (f64 truncates to ...102), then 0.1 / 0.9.
        let sell = &authorization.orderFees[1].policies;
        assert_eq!(sell[0].kind, 0);
        assert_eq!(sell[0].surplusFactor, U256::from(10u64.pow(18)));
        assert_eq!(sell[0].volumeFactor, U256::from(10_101_010_101_010_102u64));
        assert_eq!(sell[1].kind, 2);
        assert_eq!(sell[1].volumeFactor, U256::from(111_111_111_111_111_120u64));
        assert!(authorization.orderFees[2].policies.is_empty());
        assert_eq!(
            authorization.priceTokens,
            [Address::repeat_byte(8), Address::repeat_byte(9)]
        );
        assert_eq!(authorization.nativePrices, [U256::from(1), U256::from(2)]);
    }

    #[test]
    fn native_token_falls_back_to_weth() {
        let weth = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);
        let price = |token| (token == weth).then_some(U256::from(7));
        assert_eq!(
            native_prices([NATIVE_TOKEN, weth, other], weth, price),
            [(NATIVE_TOKEN, U256::from(7)), (weth, U256::from(7))]
        );
    }

    #[test]
    fn digest_matches_the_wrapper() {
        // The digest `BufferManagerWrapper.authorizationDigest` returns for the
        // same authorization, on chain 1 with the wrapper at this address.
        let order = |byte: u8, side, policies| TradedOrder {
            digest: B256::with_last_byte(byte),
            side,
            policies,
        };
        let authorization = authorization(
            alloy_primitives::address!("000000000000000000000000000000000000abcd"),
            7,
            U256::from(100),
            [
                order(
                    0x11,
                    Side::Sell,
                    vec![
                        FeePolicy::PriceImprovement {
                            factor: 0.5,
                            max_volume_factor: 0.01,
                            quote: protocol_fees::Quote {
                                sell_amount: U256::from(1000),
                                buy_amount: U256::from(1900),
                                fee: U256::from(3),
                                solver: Address::ZERO,
                            },
                        },
                        FeePolicy::Volume { factor: 0.1 },
                    ],
                ),
                order(0x22, Side::Buy, vec![]),
            ],
            [
                (
                    alloy_primitives::address!("0000000000000000000000000000000000009999"),
                    U256::from(2) * U256::from(10u64).pow(U256::from(18)),
                ),
                (
                    alloy_primitives::address!("0000000000000000000000000000000000008888"),
                    U256::from(1),
                ),
            ],
        )
        .unwrap();
        let domain = domain(
            1,
            alloy_primitives::address!("5991A2dF15A8F6A256D3Ec51E99254Cd3fb576A9"),
        );
        assert_eq!(
            authorization.eip712_signing_hash(&domain),
            alloy_primitives::b256!(
                "7bf55b5f13ac97da7bc8ef7dce26e4c57cc5b633a19d76bb712c5d6aefad92b2"
            )
        );
    }

    #[tokio::test]
    async fn wrapper_data_decodes_and_recovers_the_signer() {
        let authorization = authorization(
            Address::repeat_byte(1),
            7,
            U256::from(100),
            [],
            [(Address::repeat_byte(8), U256::from(1))],
        )
        .unwrap();
        let domain = domain(1, Address::repeat_byte(2));
        let signer = PrivateKeySigner::random();
        let data = sign(&authorization, &domain, &signer).await.unwrap();

        let (decoded, signature) = <(
            abi::SettlementAuthorization,
            alloy_sol_types::sol_data::Bytes,
        )>::abi_decode_params(&data)
        .unwrap();
        assert_eq!(decoded, authorization);
        let signature = Signature::try_from(signature.as_ref()).unwrap();
        assert_eq!(signature.as_bytes()[64], 27 + u8::from(signature.v()));
        assert_eq!(
            signature
                .recover_address_from_prehash(&authorization.eip712_signing_hash(&domain))
                .unwrap(),
            signer.address()
        );
    }

    #[test]
    fn simulation_data_is_signed_by_the_simulation_signer() {
        let authorization = authorization(Address::ZERO, 0, U256::MAX, [], []).unwrap();
        let domain = domain(1, Address::repeat_byte(2));
        let data = simulation_wrapper_data(&authorization, &domain);
        let (_, signature) = <(
            abi::SettlementAuthorization,
            alloy_sol_types::sol_data::Bytes,
        )>::abi_decode_params(&data)
        .unwrap();
        let signature = Signature::try_from(signature.as_ref()).unwrap();
        let signer = signature
            .recover_address_from_prehash(&authorization.eip712_signing_hash(&domain))
            .unwrap();
        assert_eq!(signer.into_word(), simulation_signer_slot_value());
    }
}
