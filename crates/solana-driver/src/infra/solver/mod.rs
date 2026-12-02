//! HTTP client for solver engines.
//!
//! The driver posts each auction to the configured engines on `/solve` and
//! collects their solutions. Engines are opaque HTTP services.
//! Solver-specific behavior lives in the solver engine crate, not here.

use {
    crate::{
        domain::{
            self,
            execution_cost::Charge,
            settlement::MaxNativeShortfall,
            solver_fee::SolverFee,
        },
        infra::{
            config::{self, FeeHandler},
            solver::dto::auction::Auction,
        },
    },
    cow_solana_signer::Signer,
    solana_sdk::{pubkey::Pubkey, transaction::VersionedTransaction},
    std::{collections::HashMap, num::NonZero, sync::Arc},
    thiserror::Error,
};

pub mod dto;

/// A configured solver engine HTTP client.
#[derive(Clone)]
pub struct Solver {
    name: String,
    signer: Arc<Signer>,
    client: reqwest::Client,
    base_url: reqwest::Url,
    solve_every_nth_auction: Option<NonZero<u64>>,
    fee_handler: FeeHandler,
    solver_fee: Option<SolverFee>,
    max_native_shortfall: Option<MaxNativeShortfall>,
    cosign: bool,
}

impl Solver {
    /// The human-readable name of this solver, for logs and metrics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The solver's on-chain identity, derived from its signer.
    pub fn pubkey(&self) -> Pubkey {
        self.signer.pubkey()
    }

    /// The solver's settlement signer.
    pub(crate) fn signer(&self) -> &Signer {
        &self.signer
    }

    /// The auction-id stride this solver participates at, when throttled.
    pub fn solve_every_nth_auction(&self) -> Option<NonZero<u64>> {
        self.solve_every_nth_auction
    }

    /// Who prices the execution costs into this solver's fills.
    pub fn fee_handler(&self) -> FeeHandler {
        self.fee_handler
    }

    /// The volume-based solver fee, `None` when no fee is configured.
    pub fn solver_fee(&self) -> Option<SolverFee> {
        self.solver_fee
    }

    /// The largest share of the native SOL payouts the solver's own SOL
    /// covers, `None` when it covers none.
    pub fn max_native_shortfall(&self) -> Option<MaxNativeShortfall> {
        self.max_native_shortfall
    }

    /// Whether the engine adds the signatures of a settlement's other signers
    /// through `/cosign`.
    pub fn cosigns(&self) -> bool {
        self.cosign
    }

    /// Build a solver client from its configuration, loading the signer the
    /// config names: a local keypair file or an AWS KMS key.
    pub async fn new(config: &config::Solver) -> Result<Self, Error> {
        let signer = config.signer.load().await.map_err(|error| Error::Signer {
            solver: config.name.clone(),
            error,
        })?;
        tracing::info!(
            solver = %config.name,
            pubkey = %signer.pubkey(),
            "loaded solver signer"
        );
        Ok(Self {
            name: config.name.clone(),
            signer: Arc::new(signer),
            client: reqwest::Client::new(),
            base_url: config.endpoint.clone(),
            solve_every_nth_auction: config.solve_every_nth_auction,
            fee_handler: config.fee_handler,
            solver_fee: config.solver_fee_bps,
            max_native_shortfall: config.max_native_shortfall_bps,
            cosign: config.cosign,
        })
    }

    /// POST the auction to this engine's `/solve` endpoint and return the
    /// domain solutions it produced. An auction with no order left to send
    /// after `charge` is not posted.
    ///
    /// `program_id` is the settlement program the swap instructions are built
    /// for. `buffer_balances` holds the buy-mint buffers' balances by buffer
    /// address, `None` for a quote.
    #[tracing::instrument(name = "solver_engine", skip_all, fields(solver = %self.name))]
    pub async fn solve(
        &self,
        auction: &domain::Auction,
        program_id: Pubkey,
        charge: &Charge,
        buffer_balances: Option<&HashMap<Pubkey, u64>>,
    ) -> Result<Vec<domain::Solution>, Error> {
        let auction_dto = Auction::new(auction, self.pubkey(), program_id, charge, buffer_balances);
        if auction_dto.orders.is_empty() {
            tracing::debug!("no order to send; skipping the engine");
            return Ok(Default::default());
        }
        let body = serde_json::to_string(&auction_dto)?;

        let solve_url = self.base_url.join("solve").expect("valid /solve path");

        // Calculate the time remaining until the auction's deadline.
        let timeout = {
            let remaining = auction.deadline.signed_duration_since(chrono::Utc::now());
            if remaining <= chrono::Duration::zero() {
                tracing::warn!(
                    solver = %self.name,
                    "auction deadline exceeded before sending request to solver"
                );
                return Ok(Default::default());
            }
            // Safe: we just checked `remaining` is positive.
            remaining.to_std().unwrap()
        };
        let request = self
            .client
            .post(solve_url.as_str())
            .header("content-type", "application/json")
            .timeout(timeout)
            .body(body);

        tracing::debug!(
            origin = %solve_url.origin().ascii_serialization(),
            "sending solve request"
        );

        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::HttpStatus {
                status,
                body: response.text().await?,
            });
        }

        let solutions: dto::Solutions = response.json().await?;
        solutions
            .into_domain(&auction_dto, self.pubkey())
            .map_err(Error::BadResponse)
    }

    /// POST `transaction`, its payer slot still empty, to this engine's
    /// `/cosign` endpoint for the signatures of its other required signers.
    #[tracing::instrument(name = "solver_engine", skip_all, fields(solver = %self.name))]
    pub async fn cosign(
        &self,
        transaction: &VersionedTransaction,
    ) -> Result<VersionedTransaction, Error> {
        let body = serde_json::to_string(&dto::cosign::Transaction::new(transaction))?;
        let url = self.base_url.join("cosign").expect("valid /cosign path");
        let response = self
            .client
            .post(url.as_str())
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::HttpStatus {
                status,
                body: response.text().await?,
            });
        }
        let cosigned = response
            .json::<dto::cosign::Transaction>()
            .await?
            .into_transaction()
            .map_err(Error::Cosign)?;
        verify_cosigned(transaction, &cosigned)?;
        Ok(cosigned)
    }
}

/// The co-signed transaction must be `own` with the co-signers' slots filled:
/// the same message, the payer's slot still empty for the driver to sign, and
/// every other signature valid.
fn verify_cosigned(
    own: &VersionedTransaction,
    cosigned: &VersionedTransaction,
) -> Result<(), Error> {
    if cosigned.message != own.message {
        return Err(Error::Cosign("the message changed".into()));
    }
    if cosigned.signatures.len() != own.signatures.len()
        || cosigned.signatures.first() != own.signatures.first()
    {
        return Err(Error::Cosign(
            "the signature slots or the payer's slot changed".into(),
        ));
    }
    let bytes = cosigned.message.serialize();
    if cosigned
        .signatures
        .iter()
        .zip(cosigned.message.static_account_keys())
        .skip(1)
        .any(|(signature, key)| !signature.verify(key.as_ref(), &bytes))
    {
        return Err(Error::Cosign("a co-signature does not verify".into()));
    }
    Ok(())
}

/// Keeps only the origin of the error's URL, because the solver endpoint can
/// hold a token in its path.
impl From<reqwest::Error> for Error {
    fn from(mut err: reqwest::Error) -> Self {
        observe::redact::error_url(&mut err);
        Self::Http(err)
    }
}

#[derive(Debug, Error)]
pub enum Error {
    /// An HTTP error occurred while talking to the solver.
    #[error("HTTP error: {0}")]
    Http(#[source] reqwest::Error),
    /// The solver returned a non-success HTTP status.
    #[error("solver returned HTTP {status}: {body}")]
    HttpStatus {
        status: reqwest::StatusCode,
        body: String,
    },
    /// The solver returned a response the driver could not interpret.
    #[error("bad solver response: {0}")]
    BadResponse(#[from] dto::solution::Error),
    /// The request body could not be serialized.
    #[error("JSON serialization error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// The configured signer could not be loaded.
    #[error("failed to load the signer for solver {solver}: {error}")]
    Signer {
        solver: String,
        #[source]
        error: cow_solana_signer::Error,
    },
    /// The engine's co-signed transaction is unusable or missed the deadline.
    #[error("co-signing failed: {0}")]
    Cosign(String),
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_sdk::{
            hash::Hash,
            message::{VersionedMessage, v0},
            signature::Signature,
            signer::{Signer as _, keypair::Keypair},
        },
        solana_testlib::temp_keypair,
    };

    /// A transaction paid by `payer` with both slots empty, needing
    /// `cosigner`'s signature, and the same transaction co-signed.
    fn unsigned_and_cosigned(
        payer: &Pubkey,
        cosigner: &Keypair,
    ) -> (VersionedTransaction, VersionedTransaction) {
        let instruction = solana_system_interface::instruction::transfer(
            &cosigner.pubkey(),
            &Pubkey::new_unique(),
            1,
        );
        let message = VersionedMessage::V0(
            v0::Message::try_compile(payer, &[instruction], &[], Hash::new_unique()).unwrap(),
        );
        let bytes = message.serialize();
        let own = VersionedTransaction {
            signatures: vec![Signature::default(); 2],
            message,
        };
        let mut cosigned = own.clone();
        cosigned.signatures[1] = cosigner.sign_message(&bytes);
        (own, cosigned)
    }

    #[test]
    fn rejects_a_changed_message() {
        let (payer, cosigner) = (Pubkey::new_unique(), Keypair::new());
        let (own, _) = unsigned_and_cosigned(&payer, &cosigner);
        let (_, other) = unsigned_and_cosigned(&payer, &cosigner);
        assert!(verify_cosigned(&own, &other).is_err());
    }

    /// The payer signs after the co-sign, so a filled payer slot is refused.
    #[test]
    fn rejects_a_filled_payer_slot() {
        let payer = Keypair::new();
        let (own, mut cosigned) = unsigned_and_cosigned(&payer.pubkey(), &Keypair::new());
        cosigned.signatures[0] = payer.sign_message(&cosigned.message.serialize());
        assert!(verify_cosigned(&own, &cosigned).is_err());
    }

    /// Verification pairs signatures with keys up to the shorter list, so a
    /// dropped slot would otherwise verify.
    #[test]
    fn rejects_a_dropped_signature() {
        let (own, mut cosigned) = unsigned_and_cosigned(&Pubkey::new_unique(), &Keypair::new());
        cosigned.signatures.pop();
        assert!(verify_cosigned(&own, &cosigned).is_err());
    }

    #[tokio::test]
    async fn solve_with_past_deadline_returns_empty() {
        // Build a solver pointing at a port that is never listened on. The
        // deadline check fires before any HTTP request is sent, so this never
        // actually connects to the endpoint.
        let keypair_file = temp_keypair();
        let keypair_path = keypair_file.path().to_path_buf();
        let solver = Solver::new(&config::Solver {
            name: "test".to_owned(),
            endpoint: "http://127.0.0.1:1".parse().unwrap(),
            signer: cow_solana_signer::Config::Keypair(keypair_path),
            solve_every_nth_auction: None,
            fee_handler: FeeHandler::default(),
            solver_fee_bps: None,
            max_native_shortfall_bps: None,
            cosign: false,
        })
        .await
        .expect("solver construction should succeed");
        let auction = domain::Auction {
            id: Some(domain::Id::new(1).unwrap()),
            orders: Vec::new(),
            deadline_slot: domain::Slot(1),
            // Well in the past: the request must be skipped entirely.
            deadline: chrono::Utc::now() - chrono::Duration::seconds(10),
            creations: std::collections::HashMap::new(),
            native_prices: std::collections::HashMap::new(),
            fee_policies: std::collections::HashMap::new(),
        };

        let solutions = solver
            .solve(&auction, Pubkey::default(), &Charge::default(), None)
            .await
            .expect("solve should succeed with no solutions");
        assert!(
            solutions.is_empty(),
            "expected empty solutions, got {solutions:?}"
        );
    }
}
