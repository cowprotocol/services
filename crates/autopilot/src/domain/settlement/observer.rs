//! This module is responsible for updating the database, for each settlement
//! event that is emitted by the settlement contract.
//
// Each settlement transaction is expected to contain an auction id to uniquely
// identify the auction for which it was allowed to be brought onchain.
// This auction id is used to build the accociation between the settlement event
// and the auction in the database.
//
// Another responsibility of this module is to observe the settlement and save
// data of interest to the database. This data includes surplus, taken fees, gas
// used etc.

use {
    crate::{
        domain::{
            Metrics,
            settlement::{self, Settlement},
        },
        infra,
    },
    anyhow::{Context, Result, anyhow},
    eth_domain_types as eth,
    futures::StreamExt,
    shared::retry::retry_with_sleep,
};

#[derive(Clone)]
pub struct Observer {
    eth: infra::Ethereum,
    persistence: infra::Persistence,
    /// The `BufferManagerWrapper` settlements go through, if any.
    buffer_manager_wrapper: Option<eth::Address>,
}

impl Observer {
    /// Creates a new Observer and asynchronously schedules the first update
    /// run.
    pub fn new(
        eth: infra::Ethereum,
        persistence: infra::Persistence,
        buffer_manager_wrapper: Option<eth::Address>,
    ) -> Self {
        Metrics::init_settlement_math_errors();
        Self {
            eth,
            persistence,
            buffer_manager_wrapper,
        }
    }

    /// Post processes all outstanding settlements. This involves decoding the
    /// settlement details from the transaction and associating it with a
    /// solution proposed by a solver for the auction specified at the end of
    /// the transaction call data. If no solution can be found a dummy mapping
    /// gets saved to mark the settlement as processed. This can happen when a
    /// solver submits a solution despite not winning or if the settlement
    /// belongs to an auction that was arbitrated in another environment (i.e.
    /// prod vs. staging).
    pub async fn post_process_outstanding_settlement_transactions(&self) {
        let settlements =
            match retry_with_sleep(|| self.persistence.get_settlements_without_auction()).await {
                Ok(settlements) => settlements,
                Err(errs) => {
                    tracing::warn!(?errs, "failed to fetch unprocessed settlements");
                    return;
                }
            };

        if settlements.is_empty() {
            tracing::debug!("no unprocessed settlements found");
            return;
        }

        // On mainnet it's common to have multiple settlements in the
        // same block. So even if we process every block immediately,
        // we should still post-process multiple settlements concurrently.
        const MAX_CONCURRENCY: usize = 10;
        futures::stream::iter(settlements)
            .for_each_concurrent(MAX_CONCURRENCY, |settlement| async move {
                tracing::debug!(tx = ?settlement.transaction, "start post processing of settlement");
                match retry_with_sleep(|| self.post_process_settlement(settlement)).await {
                    Ok(_) =>  tracing::debug!(
                        tx = ?settlement.transaction,
                        "successfully post-processed settlement"
                    ),
                    Err(errs) => tracing::warn!(
                        tx = ?settlement.transaction,
                        ?errs,
                        "gave up on post-processing settlement"
                    ),
                }
            })
            .await;
    }

    async fn post_process_settlement(&self, settlement: super::SettlementEvent) -> Result<()> {
        let settlement_data = self.fetch_auction_data_for_transaction(settlement).await?;
        self.persistence
            .save_settlement(settlement, settlement_data.as_ref())
            .await
            .context("failed to update settlement")
    }

    /// Inspects the calldata of the transaction, decodes the arguments, and
    /// finds off-chain data associated with it based on the attached auction_id
    /// bytes.
    async fn fetch_auction_data_for_transaction(
        &self,
        event: super::SettlementEvent,
    ) -> Result<Option<Settlement>> {
        let tx = event.transaction;
        let transaction = match self.eth.transaction(tx).await {
            Ok(transaction)
                if !is_settled_by_event(&transaction, event, self.buffer_manager_wrapper) =>
            {
                tracing::debug!(
                    ?tx,
                    log_index = event.log_index,
                    "buffer manager transfers, not a settlement of their own"
                );
                return Ok(None);
            }
            Ok(transaction) => {
                let separator = self.eth.contracts().settlement_domain_separator();
                let settlement_contract = *self.eth.contracts().settlement().address();
                settlement::Transaction::try_new(
                    &transaction,
                    separator,
                    settlement_contract,
                    self.eth.contracts().wrapped_native_token(),
                    self.eth.contracts().authenticator(),
                    self.buffer_manager_wrapper,
                )
                .await
            }
            Err(err) => {
                return Err(anyhow!(format!(
                    "node could not find the transaction - tx: {tx:?}, err: {err:?}",
                )));
            }
        };

        match transaction {
            Ok(transaction) => {
                let auction_id = transaction.auction_id;
                match settlement::Settlement::new(transaction, &self.persistence, self.eth.chain())
                    .await
                {
                    Ok(settlement) => Ok(Some(settlement)),
                    Err(settlement::Error::Infra(err)) => {
                        // bubble up retryable error
                        Err(err)
                    }
                    Err(err) => {
                        tracing::warn!(?tx, ?auction_id, ?err, "invalid settlement");
                        Ok(None)
                    }
                }
            }
            Err(err) => {
                match err {
                    settlement::transaction::Error::MissingCalldata => {
                        tracing::error!(?tx, ?err, "invalid settlement transaction");
                        Ok(None)
                    }
                    settlement::transaction::Error::MissingAuctionId
                    | settlement::transaction::Error::InvalidTradeIndex
                    | settlement::transaction::Error::Decoding(_)
                    | settlement::transaction::Error::SignatureRecover(_)
                    | settlement::transaction::Error::OrderUidRecover(_)
                    | settlement::transaction::Error::MissingSolver => {
                        tracing::warn!(?tx, ?err, "invalid settlement transaction");
                        Ok(None)
                    }
                    settlement::transaction::Error::Authentication(_) => {
                        // This has to be a temporary error because the
                        // settlement contract
                        // guarantees that SOME allow listed contract executed
                        // the transaction.
                        Err(anyhow!(format!(
                            "could not determing solver address - err: {err:?}"
                        )))
                    }
                }
            }
        }
    }
}

/// Whether `event` is the event of `transaction`'s settlement. A settlement
/// through the `BufferManagerWrapper` that requires transfers makes them with
/// a second `settle` call after it, which emits a second `Settlement` event.
/// The wrapper settles first, so only a transaction's first event is its
/// settlement.
fn is_settled_by_event(
    transaction: &crate::domain::blockchain::Transaction,
    event: super::SettlementEvent,
    buffer_manager_wrapper: Option<eth::Address>,
) -> bool {
    buffer_manager_wrapper.is_none()
        || transaction
            .settlement_events
            .first()
            .is_none_or(|first| *first == event.log_index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_event_of_a_wrapped_transaction_is_its_settlement() {
        let transaction = crate::domain::blockchain::Transaction {
            settlement_events: vec![4, 9],
            ..Default::default()
        };
        let event = |log_index| super::super::SettlementEvent {
            block: Default::default(),
            log_index,
            transaction: Default::default(),
        };
        let wrapper = Some(eth::Address::repeat_byte(1));
        assert!(is_settled_by_event(&transaction, event(4), wrapper));
        assert!(!is_settled_by_event(&transaction, event(9), wrapper));
        // Without the wrapper, nothing changes.
        assert!(is_settled_by_event(&transaction, event(9), None));
        // A transaction without the logs (in tests) isn't filtered.
        assert!(is_settled_by_event(&Default::default(), event(9), wrapper));
    }
}
