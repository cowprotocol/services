//! Trait definitions for database and blockchain access.

#![allow(async_fn_in_trait)]

use {
    alloy::{
        eips::eip1559::Eip1559Estimation,
        primitives::{Address, B256},
    },
    anyhow::Result,
    contracts::CoWSwapEthFlow::{self, EthFlowOrder},
    database::{OrderUid, ethflow_orders::EthOrderPlacement},
};

const NO_OWNER: Address = Address::ZERO;
const INVALIDATED_OWNER: Address = Address::repeat_byte(0xff);

/// Status of an EthFlow order refund eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefundStatus {
    /// Order has already been refunded or cancelled.
    Refunded,
    /// Order is still active and eligible for refund, with the given owner
    /// address.
    NotYetRefunded(Address),
    /// Order is invalid (never created or already freed).
    Invalid,
}

/// Outcome of simulating the refund of a single order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefundSimulation {
    /// The refund succeeds and should be sent with `gas_limit`.
    Succeeds { gas_limit: u64 },
    /// The refund reverts for the given reason.
    Reverts(String),
}

impl From<CoWSwapEthFlow::CoWSwapEthFlow::ordersReturn> for RefundStatus {
    fn from(value: CoWSwapEthFlow::CoWSwapEthFlow::ordersReturn) -> Self {
        match value.owner {
            NO_OWNER => Self::Invalid,
            INVALIDATED_OWNER => Self::Refunded,
            owner => Self::NotYetRefunded(owner),
        }
    }
}

/// Database read operations.
#[cfg_attr(test, mockall::automock)]
pub trait DbRead: Send + Sync {
    /// Fetches orders eligible for refund (expired, not invalidated, not
    /// filled, meets price deviation threshold).
    async fn get_refundable_orders(
        &self,
        block_time: i64,
        min_validity_duration: i64,
        min_price_deviation: f64,
    ) -> Result<Vec<EthOrderPlacement>>;

    /// Fetches the EthFlow order data for `uid`.
    async fn get_ethflow_order_data(&self, uid: &OrderUid) -> Result<EthFlowOrder::Data>;
}

/// Blockchain read operations.
#[cfg_attr(test, mockall::automock)]
pub trait ChainRead: Send + Sync {
    /// Returns the current block's timestamp.
    async fn current_block_timestamp(&self) -> Result<u32>;

    /// Returns the configured EthFlow contract addresses.
    fn ethflow_addresses(&self) -> Vec<Address>;

    /// Queries the on-chain refund status of an order.
    async fn get_order_status(
        &self,
        ethflow_address: Address,
        order_hash: B256,
    ) -> Result<RefundStatus>;

    /// Simulates refunding `order` in its own transaction, sent from the
    /// refunder's account with `gas_price`, against the latest block.
    ///
    /// The refund reverts e.g. if the owner rejects the ETH or if `order`
    /// doesn't match an open order. Errors only if the simulation itself
    /// fails.
    async fn simulate_refund(
        &self,
        ethflow_address: Address,
        order: &EthFlowOrder::Data,
        gas_price: Eip1559Estimation,
    ) -> Result<RefundSimulation>;
}

/// Blockchain write operations.
#[cfg_attr(test, mockall::automock)]
pub trait ChainWrite: Send + Sync {
    /// Returns the gas price to send the next refund transaction with.
    async fn gas_price(&self) -> Result<Eip1559Estimation>;

    /// Submits a transaction refunding only `order`.
    async fn submit_refund(
        &mut self,
        uid: &OrderUid,
        order: EthFlowOrder::Data,
        ethflow_contract: Address,
        gas_limit: u64,
        gas_price: Eip1559Estimation,
    ) -> Result<()>;
}

#[cfg(test)]
pub mod test {
    use super::*;

    /// Gas limit returned by [`MockChainReadExt::refund_simulation_succeeds`].
    pub const SIMULATED_GAS_LIMIT: u64 = 60_000;

    /// Extension trait for `MockChainRead` to reduce mock setup boilerplate.
    pub trait MockChainReadExt {
        fn with_block_timestamp(&mut self, timestamp: u32) -> &mut Self;
        fn with_ethflow_addresses(&mut self, addresses: Vec<Address>) -> &mut Self;
        fn with_order_status(&mut self, status: RefundStatus) -> &mut Self;
        fn refund_simulation_succeeds(&mut self) -> &mut Self;
    }

    impl MockChainReadExt for MockChainRead {
        fn with_block_timestamp(&mut self, timestamp: u32) -> &mut Self {
            self.expect_current_block_timestamp()
                .returning(move || Ok(timestamp));
            self
        }

        fn with_ethflow_addresses(&mut self, addresses: Vec<Address>) -> &mut Self {
            self.expect_ethflow_addresses()
                .returning(move || addresses.clone());
            self
        }

        fn with_order_status(&mut self, status: RefundStatus) -> &mut Self {
            self.expect_get_order_status()
                .returning(move |_, _| Ok(status));
            self
        }

        fn refund_simulation_succeeds(&mut self) -> &mut Self {
            self.expect_simulate_refund().returning(|_, _, _| {
                Ok(RefundSimulation::Succeeds {
                    gas_limit: SIMULATED_GAS_LIMIT,
                })
            });
            self
        }
    }

    /// Extension trait for `MockDbRead` to reduce mock setup boilerplate.
    pub trait MockDbReadExt {
        fn with_default_ethflow_order_data(&mut self) -> &mut Self;
        fn with_refundable_orders(&mut self, orders: Vec<EthOrderPlacement>) -> &mut Self;
    }

    impl MockDbReadExt for MockDbRead {
        fn with_default_ethflow_order_data(&mut self) -> &mut Self {
            self.expect_get_ethflow_order_data()
                .returning(|_| Ok(EthFlowOrder::Data::default()));
            self
        }

        fn with_refundable_orders(&mut self, orders: Vec<EthOrderPlacement>) -> &mut Self {
            self.expect_get_refundable_orders()
                .returning(move |_, _, _| Ok(orders.clone()));
            self
        }
    }
}
