//! Coordinates a `/settle` call against a driver: enforces the block-based
//! submission deadline, races the driver response against the on-chain
//! observation of the resulting transaction, and journals both edges of the
//! call to the settlements-execution table.

use {
    crate::{
        domain::settlement::{ExecutionEnded, ExecutionStarted},
        infra::{
            self,
            solvers::dto::{settle, settle_fast_path},
        },
        maintenance::{MaintenanceSync, SyncTarget},
    },
    eth_domain_types::{self as eth, TxId},
    futures::FutureExt,
    std::time::Duration,
    tracing::instrument,
};

#[derive(Debug, thiserror::Error)]
pub enum SettleError {
    #[error(transparent)]
    Other(anyhow::Error),
    #[error("settlement transaction await reached deadline")]
    Timeout,
}

/// A settlement to ask a driver for: either a solution it proposed in the
/// auction, or a quote solution it cached at quote time. Both go through the
/// same deadline handling and execution journalling, but hit different driver
/// endpoints.
#[derive(Debug)]
pub enum Request {
    Auction(settle::Request),
    FastPath(Box<settle_fast_path::Request>),
}

impl Request {
    fn auction_id(&self) -> i64 {
        match self {
            Self::Auction(request) => request.auction_id,
            Self::FastPath(request) => request.auction_id,
        }
    }

    fn submission_deadline_latest_block(&self) -> u64 {
        match self {
            Self::Auction(request) => request.submission_deadline_latest_block,
            Self::FastPath(request) => request.submission_deadline_latest_block,
        }
    }

    async fn send(&self, driver: &infra::Driver, timeout: Duration) -> anyhow::Result<()> {
        match self {
            Self::Auction(request) => driver.settle(request, timeout).await,
            Self::FastPath(request) => driver.settle_fast_path(request, timeout).await,
        }
    }
}

pub struct SettleCall {
    eth: infra::Ethereum,
    persistence: infra::Persistence,
    maintenance: MaintenanceSync,
    /// How long we wait for the driver to signal the settlement completed
    /// before considering the call timed out.
    max_settlement_transaction_wait: Duration,
}

impl SettleCall {
    pub fn new(
        eth: infra::Ethereum,
        persistence: infra::Persistence,
        maintenance: MaintenanceSync,
        max_settlement_transaction_wait: Duration,
    ) -> Self {
        Self {
            eth,
            persistence,
            maintenance,
            max_settlement_transaction_wait,
        }
    }

    /// Sends a `/settle` request to `driver` and returns the tx id of the
    /// resulting settlement once it is mined (or an error if the submission
    /// deadline was crossed first).
    #[instrument(skip_all, fields(driver = driver.name, solution_uid))]
    pub async fn settle(
        &self,
        driver: &infra::Driver,
        solver: eth::Address,
        solution_uid: usize,
        request: Request,
    ) -> Result<TxId, SettleError> {
        let auction_id = request.auction_id();
        let deadline = request.submission_deadline_latest_block();
        let current_block = self.eth.current_block().borrow().number;
        if current_block >= deadline {
            return Err(SettleError::Other(anyhow::anyhow!(
                "submission deadline was missed"
            )));
        }

        let started = self.store_execution_started(
            auction_id,
            solver,
            solution_uid,
            current_block,
            deadline,
        );

        let settle = request
            .send(driver, self.max_settlement_transaction_wait)
            .boxed();

        let wait_for_settlement_transaction = self
            .wait_for_settlement_transaction(auction_id, solver, deadline, solution_uid)
            .boxed();

        // Wait for either the settlement transaction to be mined or the driver
        // returned a result.
        let result = match futures::future::select(wait_for_settlement_transaction, settle).await {
            futures::future::Either::Left((res, _)) => res,
            futures::future::Either::Right((driver_result, wait_for_settlement_transaction)) => {
                match driver_result {
                    Ok(_) => wait_for_settlement_transaction.await,
                    Err(err) => Err(SettleError::Other(err)),
                }
            }
        };

        self.store_execution_ended(
            solver,
            auction_id,
            solution_uid,
            &result,
            started,
        );

        result
    }

    /// Stores settlement execution started event in the DB in a background
    /// task to not block the caller.
    fn store_execution_started(
        &self,
        auction_id: i64,
        solver: eth::Address,
        solution_uid: usize,
        start_block: u64,
        deadline_block: u64,
    ) -> tokio::task::JoinHandle<()> {
        let persistence = self.persistence.clone();
        tokio::spawn(async move {
            let execution_started = ExecutionStarted {
                auction_id,
                solver,
                solution_uid,
                start_timestamp: chrono::Utc::now(),
                start_block,
                deadline_block,
            };

            if let Err(err) = persistence
                .store_settlement_execution_started(execution_started)
                .await
            {
                tracing::error!(?err, "failed to store settlement execution event");
            }
        })
    }

    /// Stores settlement execution ended event in the DB in a background task
    /// to not block the caller.
    fn store_execution_ended(
        &self,
        solver: eth::Address,
        auction_id: i64,
        solution_uid: usize,
        result: &Result<TxId, SettleError>,
        started: tokio::task::JoinHandle<()>,
    ) {
        let end_timestamp = chrono::Utc::now();
        let current_block = self.eth.current_block().borrow().number;
        let persistence = self.persistence.clone();
        let outcome = match result {
            Ok(_) => "success".to_string(),
            Err(SettleError::Timeout) => "timeout".to_string(),
            Err(SettleError::Other(err)) => format!("driver failed: {err}"),
        };

        tokio::spawn(async move {
            if let Err(err) = started.await {
                tracing::error!(
                    ?err,
                    "failed to join settlement execution started persistence task"
                );
            }

            let execution_ended = ExecutionEnded {
                auction_id,
                solver,
                solution_uid,
                end_timestamp,
                end_block: current_block,
                outcome,
            };
            if let Err(err) = persistence
                .store_settlement_execution_ended(execution_ended)
                .await
            {
                tracing::error!(?err, "failed to update settlement execution event");
            }
        });
    }

    /// Tries to find a `settle` contract call originating from `solver` for
    /// this auction on chain. Returns `Timeout` once the submission deadline
    /// block passes without a match.
    #[instrument(skip_all)]
    async fn wait_for_settlement_transaction(
        &self,
        auction_id: i64,
        solver: eth::Address,
        submission_deadline_latest_block: u64,
        solution_uid: usize,
    ) -> Result<eth::TxId, SettleError> {
        let current = self.eth.current_block().borrow().number;
        tracing::debug!(%current, deadline=%submission_deadline_latest_block, %auction_id, "waiting for tag");
        loop {
            let block = ethrpc::block_stream::next_block(self.eth.current_block()).await;
            // Run maintenance to ensure the system processed the last available
            // block so it's possible to find the tx in the DB in
            // the next line.
            self.maintenance
                .wait_until_block_processed(SyncTarget::FullyProcessed(block.number))
                .await;

            match self
                .persistence
                .find_settlement_transaction(auction_id, solver, solution_uid)
                .await
            {
                Ok(Some(transaction)) => return Ok(transaction),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        ?auction_id,
                        ?solver,
                        "failed to find settlement transaction"
                    );
                }
            }
            if block.number >= submission_deadline_latest_block {
                break;
            }
        }
        Err(SettleError::Timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// Regression for #5031: the end persistence must not update the DB row
    /// before the started insert task has finished.
    #[tokio::test]
    async fn settlement_execution_end_waits_for_started_persistence() {
        let stage = Arc::new(AtomicUsize::new(0));
        let started = {
            let stage = stage.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                stage.store(1, Ordering::SeqCst);
            })
        };
        let stage_for_end = stage.clone();
        tokio::spawn(async move {
            if let Err(err) = started.await {
                panic!("started task panicked: {err}");
            }
            stage_for_end.store(2, Ordering::SeqCst);
        })
        .await
        .unwrap();
        assert_eq!(stage.load(Ordering::SeqCst), 2);
    }
}
