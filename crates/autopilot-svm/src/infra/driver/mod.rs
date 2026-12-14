//! HTTP client for the Solana driver.

pub mod dto;

use {
    chain_types::solana::Pubkey,
    reqwest::StatusCode,
    serde::{Serialize, de::DeserializeOwned},
    std::time::Duration,
    url::Url,
};

/// Ceiling on one driver request. `/solve` covers the driver's own solver
/// round trips, so it is generous.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A configured driver endpoint.
pub struct Driver {
    /// Name for logs and metrics.
    pub name: String,
    /// The solver key the driver's solutions have to carry. `None` accepts
    /// any key.
    pub submission_address: Option<Pubkey>,
    solve_url: Url,
    settle_url: Url,
    client: reqwest::Client,
}

/// A driver call that did not produce a usable response.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The request never completed (connect, timeout, transport).
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    /// The driver answered with a non-success status.
    #[error("status {status}: {body}")]
    Status { status: StatusCode, body: String },
    /// The response body did not match the expected DTO. Carries the body,
    /// the payload is the evidence.
    #[error("body: {error}: {body}")]
    Body {
        error: serde_json::Error,
        body: String,
    },
}

/// The driver's wire error body, reduced to the routed field.
#[derive(serde::Deserialize)]
struct ErrorBody {
    kind: Kind,
}

/// Mirror of the driver API's wire error kinds. The kind strings are the
/// wire contract, kept in sync by hand. A kind this mirror does not know
/// fails the body parse, which reads as not provably unsent, the direction
/// that only over-holds.
#[derive(Debug, serde::Deserialize)]
enum Kind {
    InvalidAuctionId,
    SolverFailed,
    SolutionNotAvailable,
    DeadlineExceeded,
    TooManyPendingSettlements,
    FailedToSubmit,
    SettlementReverted,
    InvalidCreation,
    FailedToCreate,
    QuoteSameTokens,
    QuotingFailed,
    SimulationFailed,
    TransactionTooLarge,
    PriorityFeeTooHigh,
    Unknown,
}

impl Error {
    /// The kind the driver answered with. `None` for a transport failure or a
    /// body this mirror does not parse.
    fn kind(&self) -> Option<Kind> {
        let Error::Status { body, .. } = self else {
            return None;
        };
        serde_json::from_str::<ErrorBody>(body)
            .ok()
            .map(|body| body.kind)
    }

    /// Whether a failed `/settle` provably never sent the settlement
    /// transaction, so the orders can re-enter auctions immediately. Every
    /// listed kind rejects before the send. `DeadlineExceeded` stays out: the
    /// driver also answers it when the confirmation wait expired with the
    /// transaction already on the wire. Transport failures reveal nothing.
    pub fn settlement_provably_unsent(&self) -> bool {
        matches!(
            self.kind(),
            Some(
                Kind::InvalidAuctionId
                    | Kind::SolutionNotAvailable
                    | Kind::TooManyPendingSettlements
                    | Kind::InvalidCreation
                    | Kind::FailedToCreate
                    | Kind::SimulationFailed
                    | Kind::TransactionTooLarge
                    | Kind::PriorityFeeTooHigh
            )
        )
    }

    /// Whether a failed `/settle` reports that the settlement transaction
    /// landed and failed on chain. It cannot land again, so the orders can
    /// re-enter auctions immediately.
    pub fn settlement_reverted(&self) -> bool {
        matches!(self.kind(), Some(Kind::SettlementReverted))
    }
}

/// Append a path segment to the base URL. `Url::join` is RFC 3986 relative
/// resolution, which drops the base's last path segment unless it ends in a
/// slash, so a base like `http://driver/svm` would lose its prefix.
fn join(base: &Url, path: &str) -> Url {
    let base = base.as_str().trim_end_matches('/');
    let path = path.trim_start_matches('/');
    Url::parse(&format!("{base}/{path}")).expect("valid driver url")
}

impl Driver {
    pub fn new(name: String, url: &Url, submission_address: Option<Pubkey>) -> Self {
        Self {
            name,
            submission_address,
            solve_url: join(url, "solve"),
            settle_url: join(url, "settle"),
            client: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .expect("reqwest client"),
        }
    }

    /// Ask the driver for solutions to an auction.
    pub async fn solve(&self, request: &dto::SolveRequest) -> Result<dto::SolveResponse, Error> {
        self.post(self.solve_url.clone(), request).await
    }

    /// Ask the driver to submit a previously proposed solution.
    pub async fn settle(&self, request: &dto::SettleRequest) -> Result<dto::SettleResponse, Error> {
        self.post(self.settle_url.clone(), request).await
    }

    async fn post<Request, Response>(&self, url: Url, body: &Request) -> Result<Response, Error>
    where
        Request: Serialize,
        Response: DeserializeOwned,
    {
        let response = self.client.post(url).json(body).send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(Error::Status { status, body });
        }
        serde_json::from_str(&body).map_err(|error| Error::Body { error, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pre_send_rejections_count_as_provably_unsent() {
        let status = |kind: &str| Error::Status {
            status: StatusCode::BAD_REQUEST,
            body: format!(r#"{{"kind":"{kind}","description":""}}"#),
        };
        assert!(status("SimulationFailed").settlement_provably_unsent());
        assert!(status("SolutionNotAvailable").settlement_provably_unsent());
        assert!(status("TransactionTooLarge").settlement_provably_unsent());
        assert!(status("PriorityFeeTooHigh").settlement_provably_unsent());
        // The driver answers this both before and after the send.
        assert!(!status("DeadlineExceeded").settlement_provably_unsent());
        assert!(!status("FailedToSubmit").settlement_provably_unsent());
        assert!(!status("FailedToSubmit").settlement_reverted());
        // Sent and failed on chain, so it cannot land again.
        assert!(!status("SettlementReverted").settlement_provably_unsent());
        assert!(status("SettlementReverted").settlement_reverted());
        // A kind newer than this mirror must read as ambiguous.
        assert!(!status("SomeFutureKind").settlement_provably_unsent());
        let garbage = Error::Status {
            status: StatusCode::BAD_GATEWAY,
            body: "not json".to_string(),
        };
        assert!(!garbage.settlement_provably_unsent());
    }

    /// A base URL with a path and no trailing slash keeps its prefix,
    /// the case `Url::join` gets wrong.
    #[test]
    fn join_keeps_the_base_path() {
        let cases = [
            ("http://driver", "http://driver/solve"),
            ("http://driver/", "http://driver/solve"),
            ("http://driver/svm", "http://driver/svm/solve"),
            ("http://driver/svm/", "http://driver/svm/solve"),
        ];
        for (base, expected) in cases {
            let base = Url::parse(base).unwrap();
            assert_eq!(join(&base, "solve").as_str(), expected);
            assert_eq!(join(&base, "/solve").as_str(), expected);
        }
    }
}
