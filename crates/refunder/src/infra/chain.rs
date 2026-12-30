//! Blockchain access via Alloy.

use {
    crate::traits::{ChainRead, RefundSimulation, RefundStatus},
    alloy::primitives::Address,
    anyhow::{Result, anyhow},
    contracts::CoWSwapEthFlow::{self, CoWSwapEthFlow::CoWSwapEthFlowErrors, EthFlowOrder},
    ethrpc::{AlloyProvider, block_stream::timestamp_of_current_block_in_seconds},
    std::collections::HashMap,
};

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
    ) -> Result<RefundSimulation> {
        let result = self
            .contract(ethflow_address)?
            .invalidateOrder(order.clone())
            .from(self.refunder)
            .call()
            .await;
        let err = match result {
            Ok(_) => return Ok(RefundSimulation::Succeeds),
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
