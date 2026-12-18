//! Client for the drivers' quote routes.

use {
    super::verifier::{self, Simulation, Verifier},
    configs::order_quoting::ExternalSolver,
    event_bus_dto::{
        OrderKind,
        PriceEstimateEvent,
        QueryFields,
        SolanaSimulationEvent,
        price_estimate::EstimateResult,
        solana_simulation::{Reason as EventReason, Verdict as EventVerdict},
    },
    futures::{StreamExt, stream::FuturesUnordered},
    observe::tracing::distributed::headers::{Destination, tracing_headers},
    reqwest::Client,
    serde::{Deserialize, Serialize},
    serde_with::{DisplayFromStr, base64::Base64, serde_as},
    solana_sdk::{pubkey::Pubkey, transaction::VersionedTransaction},
    std::{
        num::NonZero,
        time::{Duration, Instant},
    },
    url::Url,
};

/// Time reserved out of the budget for the driver to convert a solution and
/// for the response to travel back. The driver spends everything up to the
/// deadline it is given, so without a reserve a near-deadline answer races
/// this client's own timeout.
const RESPONSE_RESERVE: Duration = Duration::from_millis(500);

/// Asks every configured driver to quote an order.
#[derive(Clone, Debug)]
pub struct Quoter {
    client: Client,
    drivers: Vec<ExternalSolver>,
    timeout: Duration,
}

/// The order to quote.
#[derive(Debug)]
pub struct Order {
    pub sell_token: Pubkey,
    pub buy_token: Pubkey,
    pub amount: u64,
    pub kind: Kind,
    /// The wallet the quoted order belongs to, for the driver to build its
    /// settlement against. `None` asks for no settlement.
    pub owner: Option<Pubkey>,
    /// The account that asked for the quote.
    pub from: Pubkey,
}

impl Order {
    fn query_fields(&self) -> QueryFields {
        QueryFields {
            sell_token: self.sell_token.to_string(),
            buy_token: self.buy_token.to_string(),
            in_amount: self.amount.to_string(),
            kind: match self.kind {
                Kind::Sell => OrderKind::Sell,
                Kind::Buy => OrderKind::Buy,
            },
        }
    }

    /// Emit one driver's answer to this order as a `priceEstimate` event.
    fn emit_quote_event(
        &self,
        timeout: Duration,
        driver: &str,
        elapsed: Duration,
        solver: Option<Pubkey>,
        result: EstimateResult,
    ) {
        observe::event_bus::publish_event(PriceEstimateEvent {
            query: self.query_fields(),
            from: self.from.to_string(),
            timeout: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            elapsed: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            estimator: driver.to_owned(),
            solver: solver.map(|solver| solver.to_string()),
            quote_id: None,
            result,
        });
    }

    /// Emit the verifier's simulation of `driver`'s quote of this order as a
    /// `solanaSimulation` event.
    fn emit_simulation_event(&self, driver: &str, solver: Pubkey, simulation: Simulation) {
        let judgement = simulation.judgement;
        observe::event_bus::publish_event(SolanaSimulationEvent {
            query: self.query_fields(),
            estimator: driver.to_owned(),
            solver: solver.to_string(),
            slot: simulation.slot,
            transactions: simulation.transactions,
            verdict: match judgement.verdict() {
                verifier::Verdict::Verified => EventVerdict::Verified,
                verifier::Verdict::Unverified => EventVerdict::Unverified,
                verifier::Verdict::Inaccurate => EventVerdict::Inaccurate,
            },
            reason: judgement.reason.map(|reason| match reason {
                verifier::Reason::CreationFails => EventReason::CreationFails,
                verifier::Reason::SimulationStoppedShort => EventReason::SimulationStoppedShort,
                verifier::Reason::SettlementFails => EventReason::SettlementFails,
                verifier::Reason::NoAccountsReported => EventReason::NoAccountsReported,
                verifier::Reason::DeliversLessThanQuoted => EventReason::DeliversLessThanQuoted,
                verifier::Reason::BuffersPayForOrder => EventReason::BuffersPayForOrder,
            }),
            error: judgement.error,
            compute_units: judgement.compute_units,
        });
    }
}

/// Which amount the order fixes.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Sell,
    Buy,
}

/// What a driver quoted.
#[derive(Clone, Debug)]
pub struct Quote {
    pub sell_amount: u64,
    pub buy_amount: u64,
    /// The solver that produced the quote.
    pub solver: Pubkey,
    /// The network fee of settling the quoted route, in lamports. Zero when
    /// the driver reports none.
    pub network_fee: u64,
    /// The settlement of the quoted route against the order's wallet,
    /// unsigned. `None` when the driver answered none or a malformed one.
    pub transaction: Option<VersionedTransaction>,
    /// Whether the verification confirmed the amounts.
    pub verified: bool,
    /// The driver that answered, as labelled in metrics.
    pub driver: String,
    /// How long the driver took to answer.
    pub elapsed: Duration,
}

impl Quote {
    /// Counts this quote as the winner of its quote competition.
    pub fn count_win(&self, kind: Kind) {
        let kind = match kind {
            Kind::Sell => "sell",
            Kind::Buy => "buy",
        };
        metrics()
            .competition_price_estimator_queries_won
            .with_label_values(&[self.driver.as_str(), kind])
            .inc();
    }
}

/// Why one driver gave no quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EstimateFailure {
    /// The driver has no route.
    NoLiquidity,
    /// The driver rate limits.
    RateLimited,
    /// The driver failed or answered no quote.
    InternalError,
    /// The verification dropped the quote.
    Inaccurate,
}

impl EstimateFailure {
    /// The `price_estimates` metric result.
    fn as_str(self) -> &'static str {
        match self {
            Self::NoLiquidity => "no_liquidity",
            Self::RateLimited => "rate_limited",
            Self::InternalError => "estimator_internal_error",
            Self::Inaccurate => "inaccurate",
        }
    }

    /// The `priceEstimate` event error, in the wording of the EVM estimator
    /// and trade verifier errors.
    fn event_error(self) -> &'static str {
        match self {
            Self::NoLiquidity => "No liquidity",
            Self::RateLimited => "Rate limited",
            Self::InternalError => "driver quote failed",
            Self::Inaccurate => "buffers pay for order",
        }
    }
}

/// Why no driver quoted.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("no driver has a route")]
    NoLiquidity,
    #[error("a driver failed to quote")]
    DriverFailed,
}

impl Error {
    /// The error of a competition whose drivers failed with these
    /// `price_estimates` results: no liquidity only when every driver has no
    /// route, as the EVM quote competition ranks any other estimator error
    /// above a missing route.
    fn of(failures: &[EstimateFailure]) -> Self {
        if failures
            .iter()
            .all(|failure| *failure == EstimateFailure::NoLiquidity)
        {
            Self::NoLiquidity
        } else {
            Self::DriverFailed
        }
    }
}

#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestBody {
    #[serde_as(as = "DisplayFromStr")]
    sell_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    buy_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    amount: u64,
    kind: Kind,
    deadline: chrono::DateTime<chrono::Utc>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<Pubkey>,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResponseBody {
    #[serde_as(as = "DisplayFromStr")]
    sell_amount: u64,
    #[serde_as(as = "DisplayFromStr")]
    buy_amount: u64,
    #[serde_as(as = "DisplayFromStr")]
    solver: Pubkey,
    /// Absent from a driver that does not report it.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    network_fee: Option<u64>,
    /// The settlement in the wire format, absent from a driver that answers
    /// none.
    #[serde_as(as = "Option<Base64>")]
    #[serde(default)]
    transaction: Option<Vec<u8>>,
}

#[derive(Deserialize)]
struct ErrorBody {
    kind: String,
}

impl Quoter {
    pub fn new(drivers: Vec<ExternalSolver>, timeout: Duration) -> Self {
        Self {
            client: Client::new(),
            drivers,
            timeout,
        }
    }

    /// Quote `order` on every driver concurrently and return every answer,
    /// each one checked by the `verifier` as soon as it arrives. With
    /// `early_return`, return as soon as that many drivers answered and
    /// cancel the requests still running.
    pub async fn quotes(
        &self,
        order: &Order,
        early_return: Option<NonZero<usize>>,
        verifier: Option<&Verifier>,
    ) -> Result<Vec<Quote>, Error> {
        let mut pending: FuturesUnordered<_> = self
            .drivers
            .iter()
            .map(|driver| self.quote_one(driver, order, verifier))
            .collect();
        let mut quotes = Vec::new();
        let mut failures = Vec::new();
        while let Some(quoted) = pending.next().await {
            match quoted {
                Ok(quote) => quotes.push(quote),
                Err(failure) => failures.push(failure),
            }
            if early_return.is_some_and(|required| quotes.len() >= required.get()) {
                break;
            }
        }
        if quotes.is_empty() {
            return Err(Error::of(&failures));
        }
        Ok(quotes)
    }

    /// Quote `order` on one driver. A failure is logged, counted and returned
    /// as its `price_estimates` result: a `QuotingFailed` reply means no
    /// route, which is a routine outcome, while anything else is that driver
    /// misbehaving.
    async fn quote_one(
        &self,
        driver: &ExternalSolver,
        order: &Order,
        verifier: Option<&Verifier>,
    ) -> Result<Quote, EstimateFailure> {
        let start = Instant::now();
        let quoted = self.ask(driver, order).await;
        let elapsed = start.elapsed();
        let metrics = metrics();
        metrics
            .price_estimation_times
            .with_label_values(&[driver.name.as_str()])
            .observe(elapsed.as_secs_f64());
        let result = match &quoted {
            Ok(_) => "success",
            Err(failure) => failure.as_str(),
        };
        metrics
            .price_estimates
            .with_label_values(&[driver.name.as_str(), result])
            .inc();
        // Every driver that finishes, answered or failed: a driver that fails
        // never reaches the quote competition, and a request where they all
        // fail logs no competition at all.
        tracing::debug!(
            driver = %driver.name,
            result,
            elapsed_ms = elapsed.as_millis() as u64,
            ?order,
            "new price estimate"
        );
        let quoted = quoted.inspect_err(|failure| {
            let result = EstimateResult::Err {
                error: failure.event_error().to_owned(),
            };
            order.emit_quote_event(self.timeout, &driver.name, elapsed, None, result);
        })?;
        let transaction = quoted.transaction.as_deref().and_then(|bytes| {
            wincode::deserialize(bytes)
                .inspect_err(|err| {
                    tracing::warn!(
                        driver = %driver.name,
                        ?err,
                        "driver quote transaction malformed"
                    )
                })
                .ok()
        });
        let quote = Quote {
            sell_amount: quoted.sell_amount,
            buy_amount: quoted.buy_amount,
            solver: quoted.solver,
            network_fee: quoted.network_fee.unwrap_or(0),
            transaction,
            verified: false,
            driver: driver.name.clone(),
            elapsed,
        };
        self.verify(order, quote, verifier, start).await
    }

    /// Verify `quote` of `order` when there is a `verifier`, and emit its
    /// `priceEstimate` event and, when it was simulated, its
    /// `solanaSimulation` event. As on EVM, the `priceEstimate` elapsed time
    /// since `start` includes the verification.
    async fn verify(
        &self,
        order: &Order,
        quote: Quote,
        verifier: Option<&Verifier>,
        start: Instant,
    ) -> Result<Quote, EstimateFailure> {
        let (driver, solver) = (quote.driver.clone(), quote.solver);
        let (quote, simulation) = match (verifier, order.owner) {
            (Some(verifier), Some(owner)) => verifier.verify(order, owner, quote).await,
            _ => (Some(quote), None),
        };
        let result = match &quote {
            Some(quote) => EstimateResult::Ok {
                out_amount: match order.kind {
                    Kind::Sell => quote.buy_amount,
                    Kind::Buy => quote.sell_amount,
                }
                .to_string(),
                gas: quote.network_fee.to_string(),
                verified: quote.verified,
            },
            None => EstimateResult::Err {
                error: EstimateFailure::Inaccurate.event_error().to_owned(),
            },
        };
        let elapsed = start.elapsed();
        order.emit_quote_event(self.timeout, &driver, elapsed, Some(solver), result);
        if let Some(simulation) = simulation {
            order.emit_simulation_event(&driver, solver, simulation);
        }
        quote.ok_or(EstimateFailure::Inaccurate)
    }

    /// Ask one driver to quote `order`. An error is the `price_estimates`
    /// result the failure counts as.
    async fn ask(
        &self,
        driver: &ExternalSolver,
        order: &Order,
    ) -> Result<ResponseBody, EstimateFailure> {
        let url = quote_url(&driver.url);
        let body = RequestBody {
            sell_token: order.sell_token,
            buy_token: order.buy_token,
            amount: order.amount,
            kind: order.kind,
            deadline: chrono::Utc::now() + self.timeout.saturating_sub(RESPONSE_RESERVE),
            owner: order.owner,
        };
        let response = self
            .client
            .post(url)
            .json(&body)
            .timeout(self.timeout)
            .headers(tracing_headers(Destination::External))
            .send()
            .await
            .map_err(|err| {
                tracing::warn!(
                    driver = %driver.name,
                    err = ?err.without_url(),
                    "driver quote request failed"
                );
                EstimateFailure::InternalError
            })?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        // A driver may answer its error under a success status, so the body
        // tells a quote from a failure, as on the EVM orderbook.
        if status.is_success()
            && let Ok(quote) = serde_json::from_str(&body)
        {
            return Ok(quote);
        }
        let result = failure(status, &body);
        if result == EstimateFailure::NoLiquidity {
            tracing::debug!(driver = %driver.name, body, "driver found no quote");
        } else {
            tracing::warn!(driver = %driver.name, %status, body, "driver quote failed");
        }
        Err(result)
    }
}

/// The driver's `/quote` route, with or without a trailing slash on its URL.
fn quote_url(driver: &Url) -> Url {
    let mut url = driver.clone();
    url.path_segments_mut()
        .expect("driver URL can be a base")
        .pop_if_empty()
        .push("quote");
    url
}

/// The `price_estimates` result of a driver's answer that is no quote:
/// `QuotingFailed` means no route, 429 rate limiting, anything else a driver
/// fault.
fn failure(status: reqwest::StatusCode, body: &str) -> EstimateFailure {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return EstimateFailure::RateLimited;
    }
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(error) if error.kind == "QuotingFailed" => EstimateFailure::NoLiquidity,
        _ => EstimateFailure::InternalError,
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Driver quotes by driver and result.
    #[metric(labels("estimator_type", "result"))]
    price_estimates: prometheus::IntCounterVec,
    /// Duration of each driver quote request.
    #[metric(labels("estimator_type"))]
    price_estimation_times: prometheus::HistogramVec,
    /// Quotes won by driver and order kind.
    #[metric(labels("estimator_type", "order_kind"))]
    competition_price_estimator_queries_won: prometheus::IntCounterVec,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        base64::{Engine, prelude::BASE64_STANDARD},
        reqwest::StatusCode,
        solana_sdk::{
            hash::Hash,
            instruction::{AccountMeta, Instruction},
            message::{VersionedMessage, v1},
            signature::Signature,
        },
    };

    #[test]
    fn quote_route_extends_the_driver_path() {
        for driver in ["http://driver/reqn", "http://driver/reqn/"] {
            assert_eq!(
                quote_url(&driver.parse().unwrap()).as_str(),
                "http://driver/reqn/quote"
            );
        }
        assert_eq!(
            quote_url(&"http://driver".parse().unwrap()).as_str(),
            "http://driver/quote"
        );
    }

    #[test]
    fn counts_only_quoting_failed_as_no_liquidity() {
        let error = |kind: &str| format!(r#"{{"kind":"{kind}","description":"test"}}"#);
        assert_eq!(
            failure(StatusCode::BAD_REQUEST, &error("QuotingFailed")),
            EstimateFailure::NoLiquidity
        );
        assert_eq!(
            failure(StatusCode::BAD_REQUEST, &error("SolverFailed")),
            EstimateFailure::InternalError
        );
        assert_eq!(
            failure(StatusCode::TOO_MANY_REQUESTS, ""),
            EstimateFailure::RateLimited
        );
        assert_eq!(
            failure(StatusCode::INTERNAL_SERVER_ERROR, "upstream down"),
            EstimateFailure::InternalError
        );
    }

    /// A driver stand-in answering every `/quote` with `status` and `body`.
    async fn driver(status: StatusCode, body: &'static str) -> ExternalSolver {
        let app = axum::Router::new().route(
            "/quote",
            axum::routing::post(move || async move { (status, body) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        ExternalSolver {
            name: "test".to_owned(),
            url: format!("http://{addr}/").parse().unwrap(),
        }
    }

    async fn quotes(drivers: Vec<ExternalSolver>) -> Result<Vec<Quote>, Error> {
        let order = Order {
            sell_token: Pubkey::new_unique(),
            buy_token: Pubkey::new_unique(),
            amount: 1_000,
            kind: Kind::Sell,
            owner: None,
            from: Pubkey::new_unique(),
        };
        Quoter::new(drivers, Duration::from_secs(1))
            .quotes(&order, None, None)
            .await
    }

    /// A driver's `QuotingFailed` is no route under any status, as the EVM
    /// orderbook reads a driver's error from the body alone. A success
    /// status with any other body is a driver fault.
    #[tokio::test]
    async fn reads_a_drivers_missing_route_whatever_the_status() {
        let no_route = r#"{"kind":"QuotingFailed","description":"No valid quote found"}"#;
        for status in [StatusCode::BAD_REQUEST, StatusCode::OK] {
            let failed = quotes(vec![driver(status, no_route).await]).await;
            assert_eq!(failed.unwrap_err(), Error::NoLiquidity, "{status}");
        }
        let malformed = quotes(vec![driver(StatusCode::OK, r#"{"amount":"1"}"#).await]).await;
        assert_eq!(malformed.unwrap_err(), Error::DriverFailed);
    }

    /// v1 is the version whose wire format bincode cannot read.
    #[tokio::test]
    async fn reads_a_drivers_v1_settlement_in_the_wire_format() {
        let payer = Pubkey::new_unique();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(payer, true)],
        );
        let config = v1::TransactionConfig {
            priority_fee: Some(5_000),
            compute_unit_limit: Some(1_400_000),
            loaded_accounts_data_size_limit: Some(64 * 1024 * 1024),
            heap_size: None,
        };
        let message = v1::Message::try_compile_with_config(
            &payer,
            &[instruction],
            Hash::new_unique(),
            config,
        )
        .unwrap();
        let settlement = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::V1(message),
        };
        let body = serde_json::json!({
            "sellAmount": "1000",
            "buyAmount": "900",
            "solver": payer.to_string(),
            "transaction": BASE64_STANDARD.encode(wincode::serialize(&settlement).unwrap()),
        });
        let quoted = quotes(vec![driver(StatusCode::OK, body.to_string().leak()).await]).await;
        assert_eq!(quoted.unwrap()[0].transaction, Some(settlement));
    }

    #[test]
    fn no_quote_is_no_liquidity_only_when_every_driver_lacks_a_route() {
        use EstimateFailure::*;
        assert_eq!(Error::of(&[NoLiquidity, NoLiquidity]), Error::NoLiquidity);
        assert_eq!(Error::of(&[NoLiquidity, RateLimited]), Error::DriverFailed);
        assert_eq!(Error::of(&[InternalError]), Error::DriverFailed);
        // No driver to ask has no route either.
        assert_eq!(Error::of(&[]), Error::NoLiquidity);
    }
}
