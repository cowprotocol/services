pub mod encoding;
pub mod ethereum;
pub mod report;
pub mod simulation_builder;
pub mod state_override_stream;
pub mod tenderly;
mod utils;

use {
    crate::state_override_stream::SimulationOverrides,
    alloy_eips::BlockId,
    alloy_primitives::Address,
    alloy_rpc_types::state::StateOverride,
    eth_domain_types::{self as eth, AccessList, Tx},
    http_client::HttpClientFactory,
    observe::future::Measure,
};
pub use {ethereum::Ethereum, tenderly::Tenderly};

#[derive(Debug, Clone)]
pub struct Simulator {
    inner: Inner,
    eth: Ethereum,
    disable_access_lists: bool,
    disable_gas: Option<eth::Gas>,
    simulation_overrides: Option<SimulationOverrides>,
    /// Applied to every gas simulation, on top of `simulation_overrides`.
    static_overrides: StateOverride,
}

#[derive(Debug, Clone)]
enum Inner {
    Tenderly(Box<tenderly::Tenderly>),
    Ethereum,
}

impl Simulator {
    pub fn tenderly(
        config: &configs::simulator::TenderlyConfig,
        eth: Ethereum,
        http_factory: &HttpClientFactory,
    ) -> Self {
        let eth = eth.with_metric_label("tenderlySimulator".into());
        Self {
            inner: Inner::Tenderly(Box::new(tenderly::Tenderly::new(
                config,
                eth.clone(),
                http_factory,
            ))),
            eth,
            disable_access_lists: false,
            disable_gas: None,
            simulation_overrides: None,
            static_overrides: Default::default(),
        }
    }

    pub fn ethereum(eth: Ethereum) -> Self {
        let eth = eth.with_metric_label("web3Simulator".into());
        Self {
            inner: Inner::Ethereum,
            eth,
            disable_access_lists: false,
            disable_gas: None,
            simulation_overrides: None,
            static_overrides: Default::default(),
        }
    }

    /// Disable access list simulation. Some environments, such as less popular
    /// blockchains, don't support access list simulation.
    pub fn disable_access_lists(&mut self) {
        self.disable_access_lists = true;
    }

    /// Disable gas simulation. Useful for testing, but shouldn't be used in
    /// production since it will cause the driver to return invalid scores.
    pub fn disable_gas(&mut self, fixed_gas: eth::Gas) {
        self.disable_gas = Some(fixed_gas);
    }

    pub fn set_simulation_overrides(&mut self, overrides: SimulationOverrides) {
        self.simulation_overrides = Some(overrides);
    }

    /// Adds storage overrides (`state_diff`) to every gas simulation, such as
    /// the `BufferManagerWrapper` signer that simulated authorizations are
    /// signed with. Other account fields of `overrides` are ignored.
    pub fn add_static_overrides(&mut self, overrides: StateOverride) {
        self.static_overrides.extend(overrides);
    }

    /// Computes access list for sending native eth to the given receiver.
    /// This access list may be needed to make sending ETH to smart contract
    /// wallets possible.
    pub async fn access_list_for_eth_transfer(
        &self,
        from: Address,
        to: Address,
    ) -> Result<AccessList, Error> {
        let tx = eth::Tx {
            from,
            to,
            value: 1.into(),
            input: Default::default(),
            access_list: Default::default(),
        };
        if self.disable_access_lists {
            return Ok(Default::default());
        }
        let block = self.eth.current_block().borrow().number.into();
        let access_list = match &self.inner {
            Inner::Tenderly(tenderly) => {
                // function assumes `from` has the needed ETH so no state
                // overrides are needed
                tenderly
                    .simulate(tx.clone(), block, None, tenderly::GenerateAccessList::Yes)
                    .await
                    .map_err(with(tx.clone(), block))?
                    .access_list
            }
            Inner::Ethereum => self
                .eth
                .create_access_list(tx.clone())
                .await
                .map_err(with(tx.clone(), block))?,
        };
        Ok(tx.access_list.clone().merge(access_list))
    }

    /// Simulate the gas needed by a transaction.
    pub async fn gas(&self, tx: eth::Tx) -> Result<eth::Gas, Error> {
        if let Some(gas) = self.disable_gas {
            return Ok(gas);
        }
        let (block_number, block_timestamp) = {
            let block = self.eth.current_block().borrow();
            (block.number, block.timestamp)
        };
        let block = eth::BlockNo::from(block_number);
        let state_overrides = self
            .simulation_overrides
            .as_ref()
            .and_then(|overrides| overrides.overrides_for(block_number, block_timestamp));
        // The overrides are stamped for `block_number`, so the estimate has to
        // run against that block. `pending` can't carry them: its timestamp is
        // the node's wall clock, which is unknowable when the request is built
        // and moves between calls. Without overrides nothing changes.
        let block_id = match state_overrides {
            Some(_) => BlockId::number(block_number),
            None => BlockId::pending(),
        };
        let state_overrides = with_static_overrides(&self.static_overrides, state_overrides);
        Ok(match &self.inner {
            Inner::Tenderly(tenderly) => {
                tenderly
                    .simulate(
                        tx.clone(),
                        block,
                        state_overrides,
                        tenderly::GenerateAccessList::No,
                    )
                    .measure("tenderly_simulate_gas")
                    .await
                    .map_err(with(tx, block))?
                    .gas
            }
            Inner::Ethereum => self
                .eth
                .estimate_gas(tx.clone(), state_overrides, block_id)
                .await
                .map_err(with(tx, block))?,
        })
    }
}

/// `overrides` with the storage of `static_overrides` added. An account in
/// both gets the storage of each, `static_overrides` winning on a shared slot.
fn with_static_overrides(
    static_overrides: &StateOverride,
    overrides: Option<StateOverride>,
) -> Option<StateOverride> {
    if static_overrides.is_empty() {
        return overrides;
    }
    let mut overrides = overrides.unwrap_or_default();
    for (address, account) in static_overrides {
        let merged = overrides.entry(*address).or_default();
        if let Some(diff) = &account.state_diff {
            merged
                .state_diff
                .get_or_insert_default()
                .extend(diff.iter().map(|(slot, value)| (*slot, *value)));
        }
    }
    Some(overrides)
}

#[derive(Debug, thiserror::Error)]
pub enum SimulatorError {
    #[error("tenderly error: {0:?}")]
    Tenderly(#[from] tenderly::Error),
    #[error("ethereum error: {0:?}")]
    Ethereum(#[from] ethereum::Error),
    #[error("the simulated gas {0} exceeded the gas limit {1} provided in the solution")]
    GasExceeded(eth::Gas, eth::Gas),
}

#[derive(Debug, thiserror::Error)]
#[error("block: {block},  err: {err:?}, tx: {tx:?}")]
pub struct RevertError {
    pub err: SimulatorError,
    pub tx: Tx,
    pub block: eth::BlockNo,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// If a transaction reverted, forward that transaction together with the
    /// error.
    #[error(transparent)]
    Revert(#[from] Box<RevertError>),
    /// Any other error that is not related to the underlying transaction
    /// failing.
    #[error(transparent)]
    Other(#[from] SimulatorError),
}

fn with<E>(tx: Tx, block: eth::BlockNo) -> impl FnOnce(E) -> Error
where
    E: Into<SimulatorError>,
{
    move |err| {
        let err: SimulatorError = err.into();
        let tx = match &err {
            SimulatorError::Tenderly(tenderly::Error::Http(_)) => None,
            SimulatorError::Tenderly(tenderly::Error::Revert(_)) => Some(tx.clone()),
            SimulatorError::Tenderly(tenderly::Error::Other(_)) => None,
            SimulatorError::Ethereum(_) => Some(tx.clone()),
            SimulatorError::GasExceeded(..) => Some(tx.clone()),
        };
        match tx {
            Some(tx) => Error::Revert(Box::new(RevertError {
                err,
                tx: tx.clone(),
                block,
            })),
            None => Error::Other(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::B256, alloy_rpc_types::state::AccountOverride};

    fn storage(slots: &[(u8, u8)]) -> AccountOverride {
        AccountOverride {
            state_diff: Some(
                slots
                    .iter()
                    .map(|(slot, value)| {
                        (B256::with_last_byte(*slot), B256::with_last_byte(*value))
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn static_overrides_merge_into_stream_overrides() {
        let (shared, other) = (Address::repeat_byte(1), Address::repeat_byte(2));
        let static_overrides: StateOverride =
            [(shared, storage(&[(5, 9), (6, 6)]))].into_iter().collect();

        assert_eq!(with_static_overrides(&Default::default(), None), None);
        assert_eq!(
            with_static_overrides(&static_overrides, None),
            Some(static_overrides.clone())
        );

        let stream: StateOverride = [
            (shared, storage(&[(5, 1), (7, 7)])),
            (other, storage(&[(1, 1)])),
        ]
        .into_iter()
        .collect();
        let merged = with_static_overrides(&static_overrides, Some(stream)).unwrap();
        assert_eq!(merged[&shared], storage(&[(5, 9), (6, 6), (7, 7)]));
        assert_eq!(merged[&other], storage(&[(1, 1)]));
    }
}
