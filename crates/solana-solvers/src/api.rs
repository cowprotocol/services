//! HTTP API for the solver engine.
//!
//! Serves the `/solve` and `/cosign` contracts the driver calls.

use {
    crate::{
        dex::{self, Dex},
        domain::solver::Solver,
        dto::{auction::Auction, cosign},
        extract::LoggingJson,
    },
    axum::{
        Json,
        Router,
        extract::State,
        http::StatusCode,
        routing::{get, post},
    },
    serde_json::{Value, json},
    std::{future::Future, net::SocketAddr, sync::Arc},
    tower_http::limit::RequestBodyLimitLayer,
};

const REQUEST_BODY_LIMIT: usize = 10 * 1024 * 1024;

pub struct Api {
    pub addr: SocketAddr,
    pub solver: Arc<Solver<Dex>>,
}

impl Api {
    /// Bind to the configured address, returning the listener and the actual
    /// bound address (which differs from `addr` when binding to port 0).
    pub async fn bind(&self) -> std::io::Result<(tokio::net::TcpListener, SocketAddr)> {
        let listener = tokio::net::TcpListener::bind(self.addr).await?;
        let local_addr = listener.local_addr()?;
        tracing::info!(addr = %local_addr, "solana-solvers listening");
        Ok((listener, local_addr))
    }

    /// Serve the API on the given listener until `shutdown` resolves.
    pub async fn serve(
        self,
        listener: tokio::net::TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let app = Router::new()
            .route("/healthz", get(healthz))
            .route("/metrics", get(metrics))
            .route("/solve", post(solve))
            .route("/cosign", post(cosign))
            .with_state(self.solver)
            .layer(RequestBodyLimitLayer::new(REQUEST_BODY_LIMIT))
            .layer(axum::extract::DefaultBodyLimit::disable());

        // Build the routes once: serving the `Router` itself deep-clones every
        // route, middleware included, per accepted connection.
        axum::serve(listener, app.into_make_service())
            .with_graceful_shutdown(shutdown)
            .await
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn metrics() -> String {
    observe::metrics::encode(observe::metrics::get_registry())
}

/// Quote the auction's orders and return one solution per side and directed
/// mint pair, batched where the swap clears several orders.
async fn solve(
    State(solver): State<Arc<Solver<Dex>>>,
    LoggingJson(auction): LoggingJson<Auction>,
) -> Json<Value> {
    let solutions = solver.solve(&auction).await;
    Json(json!({ "solutions": solutions }))
}

/// Add the signatures the swap's other signers owe on the driver-signed
/// transaction.
async fn cosign(
    State(solver): State<Arc<Solver<Dex>>>,
    Json(request): Json<cosign::Transaction>,
) -> Result<Json<cosign::Transaction>, (StatusCode, String)> {
    let transaction = request
        .into_transaction()
        .map_err(|err| (StatusCode::BAD_REQUEST, err))?;
    let cosigned = solver.cosign(&transaction).await.map_err(|err| {
        tracing::warn!(%err, "co-signing failed");
        // The driver retries 429 and 502 until its deadline, so only a
        // failure a retry can clear gets one of those.
        let status = match err {
            dex::Error::CosignNotSupported => StatusCode::NOT_IMPLEMENTED,
            dex::Error::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            dex::Error::Http(_) => StatusCode::BAD_GATEWAY,
            dex::Error::Api { status, .. } if status >= 500 => StatusCode::BAD_GATEWAY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, err.to_string())
    })?;
    Ok(Json(cosign::Transaction::new(&cosigned)))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::{BitgetConfig, Fee},
            dex::bitget::Bitget,
        },
        base64::prelude::*,
        configs::rate_limit::Strategy,
        solana_sdk::{
            hash::Hash,
            instruction::{AccountMeta, Instruction},
            message::{VersionedMessage, v1},
            pubkey::Pubkey,
            signature::Signature,
            signer::{Signer as _, keypair::Keypair},
            transaction::VersionedTransaction,
        },
        solana_testlib::signature_results,
        std::{num::NonZeroUsize, time::Duration},
    };

    async fn serve_stand_in(app: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    /// Stands in for Bitget's `/signBgwSolTx`: decodes the base64
    /// transaction, signs `authority`'s slot, and answers in Bitget's
    /// envelope.
    async fn spawn_bitget(authority: Arc<Keypair>) -> SocketAddr {
        let app = Router::new().route(
            "/signBgwSolTx",
            post(move |Json(request): Json<Value>| async move {
                assert_eq!(request["chain"], "sol");
                let bytes = BASE64_STANDARD
                    .decode(request["transaction"].as_str().unwrap())
                    .unwrap();
                let mut transaction: VersionedTransaction = wincode::deserialize(&bytes).unwrap();
                let index = transaction
                    .message
                    .static_account_keys()
                    .iter()
                    .position(|key| *key == authority.pubkey())
                    .unwrap();
                transaction.signatures[index] =
                    authority.sign_message(&transaction.message.serialize());
                let encoded = BASE64_STANDARD.encode(wincode::serialize(&transaction).unwrap());
                Json(json!({"status": 0, "error_code": 0, "data": {"transaction": encoded}}))
            }),
        );
        serve_stand_in(app).await
    }

    /// The engine API in exempt mode over the Bitget stand-in at `bitget`.
    async fn spawn_api_over(bitget: SocketAddr) -> SocketAddr {
        let bitget = Bitget::new(&BitgetConfig {
            endpoint: format!("http://{bitget}/").parse().unwrap(),
            api_key: "key".into(),
            api_secret: "secret".into(),
            partner_code: "cowswap".into(),
            slippage_bps: 20,
            max_accounts: 48,
            fee: Fee::Exempt,
            request_timeout: Duration::from_secs(5),
        })
        .unwrap();
        let solver = Solver::new(
            Dex::Bitget(bitget),
            NonZeroUsize::new(1).unwrap(),
            Strategy::try_new(2.0, Duration::from_secs(1), Duration::from_secs(8)).unwrap(),
            NonZeroUsize::new(1).unwrap(),
        );
        let api = Api {
            addr: "127.0.0.1:0".parse().unwrap(),
            solver: Arc::new(solver),
        };
        let (listener, addr) = api.bind().await.unwrap();
        tokio::spawn(api.serve(listener, std::future::pending()));
        addr
    }

    /// `/cosign` hands the driver-signed transaction to Bitget and returns it
    /// with Bitget's signature added and nothing else changed.
    #[tokio::test]
    async fn cosigns_through_bitget() {
        let authority = Arc::new(Keypair::new());
        let addr = spawn_api_over(spawn_bitget(Arc::clone(&authority)).await).await;

        let taker = Keypair::new();
        let route = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[],
            vec![AccountMeta::new_readonly(authority.pubkey(), true)],
        );
        let message = VersionedMessage::V1(
            v1::Message::try_compile_with_config(
                &taker.pubkey(),
                &[route],
                Hash::new_unique(),
                v1::TransactionConfig::default(),
            )
            .unwrap(),
        );
        let transaction = VersionedTransaction {
            signatures: vec![
                taker.sign_message(&message.serialize()),
                Signature::default(),
            ],
            message,
        };

        let encoded = BASE64_STANDARD.encode(wincode::serialize(&transaction).unwrap());
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/cosign"))
            .json(&json!({ "transaction": encoded }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.json::<Value>().await.unwrap();
        let bytes = BASE64_STANDARD
            .decode(body["transaction"].as_str().unwrap())
            .unwrap();
        let cosigned: VersionedTransaction = wincode::deserialize(&bytes).unwrap();
        assert_eq!(cosigned.message, transaction.message);
        assert_eq!(signature_results(&cosigned), [true, true]);
    }

    /// Bitget refusing the transaction is final: `/cosign` answers 500, which
    /// the driver does not retry, rather than a retryable 502.
    #[tokio::test]
    async fn a_bitget_rejection_is_not_retryable() {
        let bitget = serve_stand_in(Router::new().route(
            "/signBgwSolTx",
            post(|| async {
                Json(json!({"status": 1, "error_code": 80006, "msg": "invalid field: transaction"}))
            }),
        ))
        .await;
        let addr = spawn_api_over(bitget).await;

        let encoded =
            BASE64_STANDARD.encode(wincode::serialize(&VersionedTransaction::default()).unwrap());
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/cosign"))
            .json(&json!({ "transaction": encoded }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
