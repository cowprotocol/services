//! Blockchain access via Alloy.

use {
    crate::traits::{ChainRead, RefundSimulation, RefundStatus},
    alloy::{eips::eip1559::Eip1559Estimation, primitives::Address},
    anyhow::{Result, anyhow},
    contracts::CoWSwapEthFlow::{self, CoWSwapEthFlow::CoWSwapEthFlowErrors, EthFlowOrder},
    ethrpc::{AlloyProvider, block_stream::timestamp_of_current_block_in_seconds},
    std::collections::HashMap,
};

/// Caps the gas limit of a refund tx at a reasonable amount to avoid bad actors
/// burning gas in the `receive()` function on purpose.
const REFUND_SIMULATION_GAS_LIMIT: u64 = 200_000;

/// Added to the gas estimate of a refund to get the gas limit to send it with.
///
/// Needed when a refund gets sequenced after a settlement (which converts all
/// ETH to WETH meaning our refund tx now first has to convert some WETH back).
const GAS_LIMIT_BUFFER: u64 = 50_000;

/// [`ChainRead`] implementation using Alloy.
pub struct AlloyChain {
    provider: AlloyProvider,
    ethflow_contracts: HashMap<Address, CoWSwapEthFlow::Instance>,
    /// Account that sends the refund transactions.
    refunder: Address,
}

impl AlloyChain {
    pub fn new(
        provider: AlloyProvider,
        ethflow_addresses: Vec<Address>,
        refunder: Address,
    ) -> Self {
        let ethflow_contracts = ethflow_addresses
            .into_iter()
            .map(|addr| {
                let instance = CoWSwapEthFlow::Instance::new(addr, provider.clone());
                (addr, instance)
            })
            .collect();
        Self {
            provider,
            ethflow_contracts,
            refunder,
        }
    }

    fn contract(&self, ethflow_address: Address) -> Result<&CoWSwapEthFlow::Instance> {
        self.ethflow_contracts
            .get(&ethflow_address)
            .ok_or_else(|| anyhow!("Unknown EthFlow contract: {ethflow_address}"))
    }
}

impl ChainRead for AlloyChain {
    async fn current_block_timestamp(&self) -> Result<u32> {
        timestamp_of_current_block_in_seconds(&self.provider).await
    }

    fn ethflow_addresses(&self) -> Vec<Address> {
        self.ethflow_contracts.keys().copied().collect()
    }

    async fn get_order_status(
        &self,
        ethflow_address: Address,
        order_hash: alloy::primitives::B256,
    ) -> Result<RefundStatus> {
        let order = self
            .contract(ethflow_address)?
            .orders(order_hash)
            .call()
            .await?;
        Ok(order.into())
    }

    async fn simulate_refund(
        &self,
        ethflow_address: Address,
        order: &EthFlowOrder::Data,
        gas_price: Eip1559Estimation,
    ) -> Result<RefundSimulation> {
        let result = self
            .contract(ethflow_address)?
            .invalidateOrder(order.clone())
            .from(self.refunder)
            .gas(REFUND_SIMULATION_GAS_LIMIT)
            .max_fee_per_gas(gas_price.max_fee_per_gas)
            .max_priority_fee_per_gas(gas_price.max_priority_fee_per_gas)
            .estimate_gas()
            .await;
        let err = match result {
            Ok(gas) => {
                return Ok(RefundSimulation::Succeeds {
                    gas_limit: gas + GAS_LIMIT_BUFFER,
                });
            }
            Err(err) => err,
        };
        if let Some(revert) = err.as_decoded_interface_error::<CoWSwapEthFlowErrors>() {
            return Ok(RefundSimulation::Reverts(format!("{revert:?}")));
        }
        match err.as_revert_data() {
            Some(data) => Ok(RefundSimulation::Reverts(data.to_string())),
            None => Err(err.into()),
        }
    }
}
