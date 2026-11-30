use {
    crate::{
        boundary::{Web3, unbuffered_web3},
        domain::mempools,
        infra::{self, solver::Account},
    },
    alloy::{
        consensus::Transaction,
        eips::{BlockNumberOrTag, eip1559::Eip1559Estimation},
        primitives::Address,
        providers::{Provider, ext::TxPoolApi},
        rpc::types::TransactionRequest,
        transports::TransportError,
    },
    anyhow::Context,
    dashmap::DashMap,
    eth_domain_types as eth,
    std::sync::Arc,
    url::Url,
};

#[derive(Clone)]
pub struct Config {
    pub target_confirm_time: std::time::Duration,
    pub retry_interval: std::time::Duration,
    /// Optional block number to use when fetching nonces. If None, uses the
    /// web3 lib's default behavior, which is `latest`.
    pub nonce_block_number: Option<BlockNumberOrTag>,
    pub url: Url,
    pub name: String,
    pub revert_protection: RevertProtection,
}

/// Prints only the host of `url`, because the rest of the URL can hold
/// credentials.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("target_confirm_time", &self.target_confirm_time)
            .field("retry_interval", &self.retry_interval)
            .field("nonce_block_number", &self.nonce_block_number)
            .field("url", &self.url.host_str().unwrap_or_default())
            .field("name", &self.name)
            .field("revert_protection", &self.revert_protection)
            .finish()
    }
}

/// Don't submit transactions with high revert risk (i.e. transactions
/// that interact with on-chain AMMs) to the public mempool.
/// This can be enabled to avoid MEV when private transaction
/// submission strategies are available. If private submission strategies
/// are not available, revert protection is always disabled.
#[derive(Debug, Clone, Copy)]
pub enum RevertProtection {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone)]
pub struct Mempool {
    transport: Web3,
    config: Config,
    last_submissions: Arc<DashMap<Address, Submission>>,
}

#[derive(Debug, Clone)]
pub struct Submission {
    pub nonce: u64,
    pub gas_price: Eip1559Estimation,
}

impl std::fmt::Display for Mempool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Mempool({})", self.config.name)
    }
}

impl Mempool {
    pub fn new(config: Config, solver_accounts: Vec<Account>) -> Self {
        let transport = unbuffered_web3(&config.url);
        // Register the solver accounts into the wallet to submit txs on their
        // behalf
        for account in solver_accounts {
            transport.wallet.register_signer(account);
        }
        Self {
            transport,
            config,
            last_submissions: Default::default(),
        }
    }

    /// Fetches the transaction count (nonce) for the given address at the
    /// specified block number. If no block number is provided in the config,
    /// uses the alloy's default behavior.
    pub async fn get_nonce(&self, address: eth::Address) -> Result<u64, mempools::Error> {
        get_nonce(
            &self.transport.provider,
            address,
            self.config.nonce_block_number,
        )
        .await
        .map_err(mempools::Error::Other)
    }

    /// Submits a transaction to the mempool. Returns optimistically as soon as
    /// the transaction is pending. `signer` is the address that signs and pays
    /// for gas (may differ from the solver address in EIP-7702 mode).
    pub async fn submit(
        &self,
        tx: eth::Tx,
        gas_price: Eip1559Estimation,
        gas_limit: eth::Gas,
        signer: eth::Address,
        nonce: u64,
    ) -> Result<eth::TxId, mempools::Error> {
        let gas_limit = gas_limit.0.try_into().map_err(anyhow::Error::from)?;
        let tx_request = tx_request(tx, gas_price, gas_limit, signer, nonce);

        let submission = self
            .transport
            .provider
            .send_transaction(tx_request)
            .await
            .inspect_err(log_rpc_error_code)
            .map_err(anyhow::Error::from);

        match submission {
            Ok(tx) => {
                tracing::debug!(
                    ?nonce,
                    ?gas_price,
                    ?gas_limit,
                    ?signer,
                    "successfully submitted tx to mempool"
                );
                self.last_submissions
                    .insert(signer, Submission { nonce, gas_price });
                Ok(eth::TxId(*tx.tx_hash()))
            }
            Err(err) => {
                // log pending tx in case we failed to replace a pending tx
                let last_submission = self.last_submission(signer);

                tracing::debug!(
                    ?err,
                    new_gas_price = ?gas_price,
                    ?nonce,
                    ?last_submission,
                    ?gas_limit,
                    ?signer,
                    "failed to submit tx to mempool"
                );
                Err(mempools::Error::Other(err))
            }
        }
    }

    /// Queries the mempool for a pending transaction of the given solver and
    /// nonce.
    pub async fn find_pending_tx_in_mempool(
        &self,
        signer: eth::Address,
        nonce: u64,
    ) -> anyhow::Result<Option<alloy::rpc::types::Transaction>> {
        let tx_pool_content = self
            .transport
            .provider
            .txpool_content_from(signer)
            .await
            .context("failed to query pending transactions")?;

        // find the one with the specified nonce
        let pending_tx = tx_pool_content
            .pending
            .into_iter()
            .chain(tx_pool_content.queued)
            .find(|(_signer, tx)| tx.nonce() == nonce)
            .map(|(_, tx)| tx);
        Ok(pending_tx)
    }

    /// Looks up the last tx that was submitted for that signer.
    pub fn last_submission(&self, signer: eth::Address) -> Option<Submission> {
        self.last_submissions
            .get(&signer)
            .map(|entry| entry.value().clone())
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn reverts_can_get_mined(&self) -> bool {
        matches!(
            self.config.revert_protection,
            infra::mempool::RevertProtection::Disabled
        )
    }
}

/// Fetches the transaction count (nonce) of `address` at `block`, or at
/// alloy's default (`latest`) when `None`.
pub async fn get_nonce(
    provider: &impl Provider,
    address: eth::Address,
    block: Option<BlockNumberOrTag>,
) -> anyhow::Result<u64> {
    let call = provider.get_transaction_count(address);
    match block {
        Some(BlockNumberOrTag::Latest) => call.latest(),
        Some(BlockNumberOrTag::Earliest) => call.earliest(),
        Some(BlockNumberOrTag::Finalized) => call.finalized(),
        Some(BlockNumberOrTag::Number(number)) => call.number(number),
        Some(BlockNumberOrTag::Pending) => call.pending(),
        Some(BlockNumberOrTag::Safe) => call.safe(),
        None => call,
    }
    .await
    .context("failed to fetch nonce")
}

/// Builds the EIP-1559 transaction request for `tx`.
pub fn tx_request(
    tx: eth::Tx,
    gas_price: Eip1559Estimation,
    gas_limit: u64,
    signer: eth::Address,
    nonce: u64,
) -> TransactionRequest {
    TransactionRequest::default()
        .from(signer)
        .to(tx.to)
        .nonce(nonce)
        .max_fee_per_gas(gas_price.max_fee_per_gas)
        .max_priority_fee_per_gas(gas_price.max_priority_fee_per_gas)
        .gas_limit(gas_limit)
        .input(tx.input.into())
        .value(tx.value.0)
        .access_list(tx.access_list.into())
}

/// Logs a hint for known JSON-RPC error codes. Codes in -32768..=-32000 mean
/// different things per chain, so only map new codes once they're understood.
fn log_rpc_error_code(err: &TransportError) {
    match err.as_error_resp().map(|resp| resp.code) {
        // Standard error, e.g. "replacement transaction underpriced".
        None | Some(-32000) => {}
        // A proxy in front of the sequencer rejected the tx (seen on Ink).
        // https://github.com/ethereum-optimism/infra/blob/a4d73e6c8afed6b2dcb007d1c6f26455df45599f/proxyd/backend.go#L140-L144
        Some(-32100) => tracing::warn!(
            "transaction rejected upstream (JSON-RPC -32100): the RPC's proxy refused it before \
             the sequencer"
        ),
        Some(code) => tracing::warn!("unexpected error code {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prints_only_the_url_host() {
        let config = Config {
            target_confirm_time: Default::default(),
            retry_interval: Default::default(),
            nonce_block_number: None,
            url: "https://user:SECRET@node.example/v2/SECRET?key=SECRET"
                .parse()
                .unwrap(),
            name: "node.example".to_owned(),
            revert_protection: RevertProtection::Disabled,
        };
        let debug = format!("{config:?}");
        assert!(debug.contains(r#"url: "node.example""#), "{debug}");
        assert!(!debug.contains("SECRET"), "{debug}");
    }
}
