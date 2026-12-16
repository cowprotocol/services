//! Signs the `BufferManagerWrapper` authorization each winning solution needs
//! to settle.

use {
    crate::domain::{self, auction::order::Side, competition::Solution},
    alloy::{
        primitives::{Address, Bytes, U256},
        signers::aws::AwsSigner,
    },
    buffer_manager::{Eip712Domain, TradedOrder, abi::SettlementAuthorization},
    configs::autopilot::buffer_manager::BufferManagerConfig,
    std::collections::HashMap,
};

pub struct BufferManager {
    domain: Eip712Domain,
    signer: AwsSigner,
    weth: Address,
}

impl BufferManager {
    /// Loads the signing key. Panics if KMS can't provide it, like the
    /// drivers' submission accounts.
    pub async fn new(config: &BufferManagerConfig, chain_id: u64, weth: Address) -> Self {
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
            weth,
        }
    }

    /// The authorization for the winner of `solution` to settle it in
    /// `auction` until block `deadline`: every order it trades with its fee
    /// policies (none for JIT orders, which aren't in the auction), and the
    /// native prices of the traded tokens.
    pub fn authorization(
        &self,
        auction: &domain::Auction,
        solution: &Solution,
        deadline: u64,
    ) -> anyhow::Result<SettlementAuthorization> {
        let auction_orders: HashMap<_, _> = auction
            .orders
            .iter()
            .map(|order| (order.uid, order))
            .collect();
        let orders = solution.orders().iter().map(|(uid, traded)| {
            let policies = auction_orders
                .get(uid)
                .map(|order| {
                    order
                        .protocol_fees
                        .iter()
                        .map(|fee| protocol_fees::FeePolicy::from(fee.policy))
                        .collect()
                })
                .unwrap_or_default();
            let side = match traded.side {
                Side::Buy => protocol_fees::Side::Buy,
                Side::Sell => protocol_fees::Side::Sell,
            };
            TradedOrder::new(&uid.0, side, policies)
        });
        let tokens = solution
            .orders()
            .values()
            .flat_map(|traded| [traded.sell.token.into(), traded.buy.token.into()]);
        let prices = buffer_manager::native_prices(tokens, self.weth, |token| {
            auction.prices.get(&token.into()).map(|price| price.get().0)
        });
        Ok(buffer_manager::authorization(
            solution.solver(),
            u64::try_from(auction.id)?,
            U256::from(deadline),
            orders,
            prices,
        )?)
    }

    /// Signs `authorization`, returning the wrapper data the driver settles
    /// with.
    pub async fn sign(&self, authorization: &SettlementAuthorization) -> anyhow::Result<Bytes> {
        Ok(buffer_manager::sign(authorization, &self.domain, &self.signer).await?)
    }
}
