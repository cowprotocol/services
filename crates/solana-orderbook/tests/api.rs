//! Integration tests for the HTTP API server.

use {
    base64::Engine,
    configs::{fee_factor::FeeFactor, orderbook::VolumeFeeConfig},
    cow_solana_rpc::{Mocks, MocksMap, RpcRequest, SolanaRPC},
    database::{
        byte_array::ByteArray,
        solana::{OrderEventLabel, OrderKind},
    },
    solana_orderbook::infra::{
        api::{Api, BannedUsers},
        db,
        prices::NativePrices,
        quoter::Quoter,
        verifier::Verifier,
    },
    solana_sdk::{program_pack::Pack, signer::Signer},
    spl_token_2022_interface::extension::{
        BaseStateWithExtensionsMut,
        ExtensionType,
        transfer_fee::TransferFeeConfig,
    },
    sqlx::PgPool,
    std::{net::SocketAddr, num::NonZero, sync::Arc, time::Duration},
    tokio_util::sync::CancellationToken,
};

async fn mock_api() -> Api {
    Api {
        addr: "0.0.0.0:0".parse().unwrap(),
        // A lazy pool at a dead endpoint keeps these tests database-free: a
        // quote insert degrades to an id-less answer, nothing else queries.
        pool: PgPool::connect_lazy("postgresql://127.0.0.1:1/").unwrap(),
        quoter: dead_quoter(),
        prices: spawn_mock_autopilot(|_| Some(1_000_000_000)).await,
        validation: Default::default(),
        quote_expiry: Duration::from_secs(60),
        fast_results_required: NonZero::new(2).unwrap(),
        volume_fee: None,
        sponsoring: None,
        verifier: None,
        app_data_size_limit: 8192,
        banned_users: Arc::new(BannedUsers::none()),
        on_chain_quote_interval: None,
    }
}

/// A quoter pointing at a dead endpoint: every quote attempt fails.
fn dead_quoter() -> Quoter {
    Quoter::new(
        vec!["http://127.0.0.1:1/".parse().unwrap()],
        Duration::from_secs(1),
    )
}

/// Spawn the API server on an ephemeral port and return its bound address.
async fn spawn_server() -> SocketAddr {
    spawn_server_with(dead_quoter()).await
}

/// Spawn the API server with the given quoter.
async fn spawn_server_with(quoter: Quoter) -> SocketAddr {
    let api = Api {
        quoter,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    // A token that is never cancelled keeps the server alive for the test.
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    addr
}

/// A tiny axum server that answers `/native_price/{mint}` with `price(mint)`,
/// or 404 without one. It stands in for the autopilot.
async fn spawn_mock_autopilot(
    price: impl Fn(&str) -> Option<u64> + Clone + Send + Sync + 'static,
) -> NativePrices {
    let app = axum::Router::new().route(
        "/native_price/{mint}",
        axum::routing::get(
            move |axum::extract::Path(mint): axum::extract::Path<String>| async move {
                match price(&mint) {
                    Some(price) => (
                        axum::http::StatusCode::OK,
                        serde_json::json!({ "price": price.to_string() }).to_string(),
                    ),
                    None => (axum::http::StatusCode::NOT_FOUND, "No liquidity".to_owned()),
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    NativePrices::new(
        format!("http://{addr}").parse().unwrap(),
        Duration::from_secs(1),
    )
}

/// A tiny axum server that answers `/quote` with a fixed response. It stands
/// in for the driver.
async fn spawn_mock_driver(response: serde_json::Value) -> SocketAddr {
    spawn_mock_driver_after(Duration::ZERO, response).await
}

/// Like [`spawn_mock_driver`], answering after `delay`.
async fn spawn_mock_driver_after(delay: Duration, response: serde_json::Value) -> SocketAddr {
    let app = axum::Router::new().route(
        "/quote",
        axum::routing::post(move || {
            let response = response.clone();
            async move {
                tokio::time::sleep(delay).await;
                axum::Json(response)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A driver stand-in with no route: every `/quote` answers the driver's
/// `QuotingFailed` error.
async fn spawn_routeless_driver() -> SocketAddr {
    let app = axum::Router::new().route(
        "/quote",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "kind": "QuotingFailed",
                    "description": "No valid quote found",
                })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
async fn healthz_returns_200() {
    let addr = spawn_server().await;
    let response = reqwest::Client::new()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

/// Request metrics carry the route template, not the requested path.
#[tokio::test]
async fn requests_count_under_their_route() {
    let addr = spawn_server().await;
    let response = reqwest::get(format!("http://{addr}/api/v1/orders/not-a-uid"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let metrics = observe::metrics::encode(observe::metrics::get_registry());
    let value = |series: &str| {
        metrics
            .lines()
            .find_map(|line| line.strip_prefix(series)?.trim().parse::<u64>().ok())
    };
    assert_eq!(
        value(r#"api_requests_complete{method="GET /api/v1/orders/{uid}",status_code="400"}"#),
        Some(1)
    );
}

/// Spawn the API server on `pool` and return the status and the body of
/// `GET /api/v1/ready`.
async fn get_ready(pool: PgPool) -> (reqwest::StatusCode, String) {
    let api = Api {
        pool,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    let response = reqwest::Client::new()
        .get(format!("http://{addr}/api/v1/ready"))
        .send()
        .await
        .unwrap();
    (response.status(), response.text().await.unwrap())
}

/// The readiness probe fails when the database does not answer.
#[tokio::test]
async fn ready_returns_500_without_a_database() {
    // The pool tries a refused connection again until the acquire timeout.
    // A short timeout keeps the test fast.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgresql://127.0.0.1:1/")
        .unwrap();
    let (status, body) = get_ready(pool).await;
    assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"errorType": "InternalServerError", "description": ""})
    );
}

/// The readiness probe passes when the database answers.
#[tokio::test]
#[ignore = "needs a local database"]
async fn solana_db_ready_returns_200() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    let (status, _) = get_ready(pool).await;
    assert_eq!(status, reqwest::StatusCode::OK);
}

/// The version route answers like the EVM orderbook's: the build's
/// `<ref>@<sha>` as plain text.
#[tokio::test]
async fn version_reports_the_build() {
    let addr = spawn_server().await;
    let response = reqwest::Client::new()
        .get(format!("http://{addr}/api/v1/version"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.text().await.unwrap(),
        observe::version::git_version()
    );
}

/// The path parameters are checked before any database read, in the API's
/// error shape.
#[tokio::test]
async fn solver_competition_rejects_malformed_path_parameters() {
    let addr = spawn_server().await;
    for (path, error_type) in [
        ("/api/v2/solver_competition/abc", "InvalidAuctionId"),
        ("/api/v2/solver_competition/-1", "InvalidAuctionId"),
        (
            "/restricted/api/v2/solver_competition/abc",
            "InvalidAuctionId",
        ),
        (
            "/api/v2/solver_competition/by_tx_hash/not-base58",
            "InvalidTransactionSignature",
        ),
    ] {
        let response = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{path}"
        );
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["errorType"], error_type, "{path}");
    }
}

#[tokio::test]
async fn shuts_down_cleanly_on_signal() {
    let api = mock_api().await;
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown_token = CancellationToken::new();
    let serve = api.serve(listener, shutdown_token.clone());
    let handle = tokio::spawn(async move { serve.await.unwrap() });

    // The server is up and serving requests.
    let response = reqwest::Client::new()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    // Trigger graceful shutdown and assert the serve future completes cleanly.
    shutdown_token.cancel();
    handle.await.unwrap();
}

/// A malformed quote body is rejected in the API's error shape, not axum's
/// plain-text default.
#[tokio::test]
async fn malformed_quote_body_keeps_the_error_shape() {
    let addr = spawn_server().await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&serde_json::json!({"sellToken": "not-a-pubkey"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({
            "errorType": "InvalidRequestBody",
            "description": "The request body could not be parsed."
        })
    );
}

/// A quote body with the given validity fields, otherwise well formed.
fn quote_body(validity: serde_json::Value) -> serde_json::Value {
    let mut body = serde_json::json!({
        "from": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "sellToken": "So11111111111111111111111111111111111111112",
        "buyToken": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        "kind": "sell",
        "sellAmountBeforeFee": "10000000"
    });
    body.as_object_mut()
        .unwrap()
        .extend(validity.as_object().unwrap().clone());
    body
}

async fn post_quote(addr: SocketAddr, body: serde_json::Value) -> (reqwest::StatusCode, String) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let json: serde_json::Value = response.json().await.unwrap();
    (
        status,
        json["errorType"].as_str().unwrap_or_default().to_owned(),
    )
}

/// Validation runs before any driver is asked, so every rejection here
/// answers 400 without reaching the dead quoter.
#[tokio::test]
async fn quote_validation_rejects_bad_orders() {
    let addr = spawn_server().await;
    let mut same_tokens = quote_body(serde_json::json!({"validFor": 1800}));
    same_tokens["buyToken"] = same_tokens["sellToken"].clone();
    // The body sells wSOL, which counts as the same token as native SOL.
    let mut unwrap = quote_body(serde_json::json!({"validFor": 1800}));
    unwrap["buyToken"] = serde_json::json!("11111111111111111111111111111111");
    let mut zero_amount = quote_body(serde_json::json!({"validFor": 1800}));
    zero_amount["sellAmountBeforeFee"] = serde_json::json!("0");

    for (body, expected) in [
        (
            quote_body(serde_json::json!({"validFor": 10})),
            "InsufficientValidTo",
        ),
        (
            quote_body(serde_json::json!({"validFor": 2 * 365 * 24 * 60 * 60})),
            "ExcessiveValidTo",
        ),
        (same_tokens, "SameBuyAndSellToken"),
        (unwrap, "SameBuyAndSellToken"),
        (zero_amount, "ZeroAmount"),
    ] {
        let (status, kind) = post_quote(addr, body).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected)
        );
    }
}

/// Without sponsoring the quote reads no wallet, so a native SOL buy quoted
/// under the rent-exempt minimum of an empty account answers
/// `InvalidNativeBuy`.
#[tokio::test]
async fn quote_rejects_a_native_buy_under_the_payout_floor() {
    for (buy_amount, expected) in [
        (
            "890879",
            (reqwest::StatusCode::BAD_REQUEST, "InvalidNativeBuy"),
        ),
        ("890880", (reqwest::StatusCode::OK, "")),
    ] {
        let driver = spawn_mock_driver(serde_json::json!({
            "sellAmount": "10000000",
            "buyAmount": buy_amount,
            "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        }))
        .await;
        let addr = spawn_server_with(Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ))
        .await;
        let mut body = quote_body(serde_json::json!({"validFor": 1800}));
        body["sellToken"] = serde_json::json!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
        body["buyToken"] = serde_json::json!("11111111111111111111111111111111");
        let (status, kind) = post_quote(addr, body).await;
        assert_eq!((status, kind.as_str()), expected);
    }
}

/// With sponsoring on, a native SOL buy quoted under the rent-exempt minimum
/// of an empty account reads its wallet: a funded wallet takes the payout, a
/// wallet the payout leaves under the minimum does not. The lookups answer
/// the sell mint, then the wallet.
#[tokio::test]
async fn quote_reads_the_wallet_of_a_small_native_buy() {
    let floor = solana_sdk::rent::Rent::default().minimum_balance(0);
    for (lamports, buy_amount, expected) in [
        (floor, 1, (reqwest::StatusCode::OK, "")),
        (1_000, floor - 1_000, (reqwest::StatusCode::OK, "")),
        (
            1_000,
            floor - 1_001,
            (reqwest::StatusCode::BAD_REQUEST, "InvalidNativeBuy"),
        ),
    ] {
        let driver = spawn_mock_driver(serde_json::json!({
            "sellAmount": "10000000",
            "buyAmount": buy_amount.to_string(),
            "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        }))
        .await;
        let wallet = solana_sdk::account::Account {
            lamports,
            owner: solana_system_interface::program::ID,
            ..Default::default()
        };
        let mocks = MocksMap::from_iter([
            (
                RpcRequest::GetMultipleAccounts,
                accounts_response(&[Some(mint_account(spl_token_interface::ID))]),
            ),
            (
                RpcRequest::GetMultipleAccounts,
                accounts_response(&[Some(wallet)]),
            ),
        ]);
        let api = Api {
            quoter: Quoter::new(
                vec![format!("http://{driver}/").parse().unwrap()],
                Duration::from_secs(1),
            ),
            sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
                funder: solana_sdk::pubkey::Pubkey::new_unique(),
                settlement_program: program_id(),
                rpc: SolanaRPC::new_mock_with_mocks_map(mocks),
                max_priority_fee_lamports: 100_000,
                mints: Default::default(),
                blockhash_catch_up: Duration::ZERO,
            }),
            ..mock_api().await
        };
        let (listener, addr) = api.bind().await.unwrap();
        let shutdown = CancellationToken::new();
        tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
        let mut body = quote_body(serde_json::json!({"validFor": 1800}));
        body["sellToken"] = serde_json::json!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
        body["buyToken"] = serde_json::json!("11111111111111111111111111111111");
        let (status, kind) = post_quote(addr, body).await;
        assert_eq!((status, kind.as_str()), expected);
    }
}

/// With a volume fee configured, the quote nets its share of the amount the
/// costs left and reports it under `costs.protocolFee` and in `total`, with
/// its basis points under `protocolFeeBps`. `feeAmount` stays the execution
/// cost, as on EVM. A factor that is not yet effective takes nothing.
#[tokio::test]
async fn quote_nets_the_volume_fee_once_effective() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let later = chrono::Utc::now() + chrono::TimeDelta::hours(1);
    // The costs leave 1_234_567 atoms, ten basis points of which are 1_234.
    for (effective_from, buy_amount, protocol_fee, total, bps) in [
        (None, "1233333", "1234", "2227874", Some("10")),
        (Some(later), "1234567", "0", "2226640", None),
    ] {
        let api = Api {
            quoter: Quoter::new(
                vec![format!("http://{driver}/").parse().unwrap()],
                Duration::from_secs(1),
            ),
            volume_fee: Some(VolumeFeeConfig {
                factor: Some(FeeFactor::new(0.001)),
                effective_from_timestamp: effective_from,
            }),
            ..mock_api().await
        };
        let (listener, addr) = api.bind().await.unwrap();
        let shutdown = CancellationToken::new();
        tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/api/v1/quote"))
            .json(&quote_body(serde_json::json!({"validFor": 1800})))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let json: serde_json::Value = response.json().await.unwrap();
        let quote = &json["quote"];
        assert_eq!(quote["sellAmount"], "7773360");
        assert_eq!(quote["buyAmount"], buy_amount);
        assert_eq!(quote["feeAmount"], "2226640");
        assert_eq!(quote["costs"]["protocolFee"], protocol_fee);
        assert_eq!(quote["costs"]["total"], total);
        assert_eq!(json.get("protocolFeeBps").and_then(|bps| bps.as_str()), bps);
    }
}

/// The full happy path: the driver's amounts come back in the EVM response
/// shape with the request's own fields echoed, net of the buy token account
/// rent and the driver's network fee at the mock price of a lamport an atom.
#[tokio::test]
async fn quote_answers_in_the_evm_shape() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let addr = spawn_server_with(Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    ))
    .await;

    let valid_to = chrono::Utc::now().timestamp() + 600;
    let mut body = quote_body(serde_json::json!({"validTo": valid_to}));
    body["receiver"] = serde_json::json!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
    body["appData"] = serde_json::json!("{}");
    body["appDataHash"] = serde_json::json!(EMPTY_APP_DATA_HASH);

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "quote": {
                "sellToken": body["sellToken"],
                "buyToken": body["buyToken"],
                "receiver": body["receiver"],
                // The requested amount minus the fee, the amount to sign is
                // the requested one.
                "sellAmount": "7773360",
                "buyAmount": "1234567",
                "validTo": valid_to,
                "appData": body["appData"],
                "appDataHash": body["appDataHash"],
                // The cut as the sell token, a lamport an atom on both sides
                // at the mocked prices.
                "feeAmount": "2226640",
                // In the buy token, at the mocked lamport an atom. Without
                // sponsoring the buy token account is not read, so it counts
                // as the costliest a settleable mint can need at the SDK's
                // default rent.
                "costs": {
                    "token": body["buyToken"],
                    "networkFees": "6400",
                    "buyTokenAtaCosts": "2220240",
                    "protocolFee": "0",
                    "total": "2226640",
                },
                "kind": "sell",
                "partiallyFillable": false,
            },
            "from": body["from"],
            "expiration": json["expiration"],
            "id": null,
            "verified": false,
            "funder": null,
        })
    );
    // The amounts are honored for about a minute from now.
    let expiration: chrono::DateTime<chrono::Utc> =
        json["expiration"].as_str().unwrap().parse().unwrap();
    let honored_for = (expiration - chrono::Utc::now()).num_seconds();
    assert!(
        (50..=60).contains(&honored_for),
        "expiration {honored_for}s away"
    );

    // A document alone answers with its hash alongside, no app data as the
    // zero hash, like the EVM orderbook.
    let zero = format!("0x{}", "00".repeat(32));
    for (app_data, expected_app_data, expected_hash) in [
        (
            Some("{}"),
            serde_json::json!("{}"),
            Some(EMPTY_APP_DATA_HASH),
        ),
        (None, serde_json::json!(zero), None),
    ] {
        let mut body = quote_body(serde_json::json!({"validTo": valid_to}));
        if let Some(app_data) = app_data {
            body["appData"] = serde_json::json!(app_data);
        }
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/api/v1/quote"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let json: serde_json::Value = response.json().await.unwrap();
        assert_eq!(json["quote"]["appData"], expected_app_data, "{app_data:?}");
        assert_eq!(
            json["quote"]
                .get("appDataHash")
                .and_then(|hash| hash.as_str()),
            expected_hash,
            "{app_data:?}"
        );
    }
}

/// A sponsoring deployment names its funder, so a client can pin the fee payer
/// of the creation transaction it signs next without carrying the address.
#[tokio::test]
async fn quote_names_the_funder_when_sponsoring_is_on() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "10000000",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
    }))
    .await;
    let funder = solana_sdk::pubkey::Pubkey::new_from_array([0x77; 32]);
    let api = Api {
        quoter: Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ),
        sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
            funder,
            settlement_program: program_id(),
            rpc: SolanaRPC::new_mock_with_mocks(Mocks::from([(
                RpcRequest::GetMultipleAccounts,
                classic_mints(),
            )])),
            max_priority_fee_lamports: 100_000,
            mints: Default::default(),
            blockhash_catch_up: Duration::ZERO,
        }),
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });

    let valid_to = chrono::Utc::now().timestamp() + 600;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&quote_body(serde_json::json!({"validTo": valid_to})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["funder"], serde_json::json!(funder.to_string()));
}

/// The lookups answer the mints, then the owner, its associated token
/// account, the buy mint and the rent sysvar. The rent comes off the buy
/// amount at the mock price of a lamport an atom.
#[tokio::test]
async fn quote_prices_the_missing_buy_token_account_by_its_mint() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "10000000",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
    }))
    .await;
    let free_fee_mint =
        solana_testlib::token_2022_mint(&[ExtensionType::TransferFeeConfig], |mint| {
            mint.init_extension::<TransferFeeConfig>(true).unwrap();
        });
    // The mainnet rent since SIMD-0437, under the SDK's default.
    let rent = solana_sdk::account::Account::new_data(
        1,
        &solana_sdk::rent::Rent::with_lamports_per_byte(5080),
        &solana_sdk::sysvar::ID,
    )
    .unwrap();
    for (buy_mint, cost) in [
        (mint_account(spl_token_interface::ID), 1_488_440_u64),
        (mint_account(spl_token_2022_interface::ID), 1_513_840),
        (free_fee_mint, 1_574_800),
    ] {
        let mints = accounts_response(&[
            Some(mint_account(spl_token_interface::ID)),
            Some(buy_mint.clone()),
        ]);
        let mocks = MocksMap::from_iter([
            (RpcRequest::GetMultipleAccounts, mints),
            (
                RpcRequest::GetMultipleAccounts,
                accounts_response(&[None, None, Some(buy_mint), Some(rent.clone())]),
            ),
        ]);
        let api = Api {
            quoter: Quoter::new(
                vec![format!("http://{driver}/").parse().unwrap()],
                Duration::from_secs(1),
            ),
            sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
                funder: solana_sdk::pubkey::Pubkey::new_unique(),
                settlement_program: cow_settlement_interface::id(),
                rpc: SolanaRPC::new_mock_with_mocks_map(mocks),
                max_priority_fee_lamports: 100_000,
                mints: Default::default(),
                blockhash_catch_up: Duration::ZERO,
            }),
            ..mock_api().await
        };
        let (listener, addr) = api.bind().await.unwrap();
        let shutdown = CancellationToken::new();
        tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });

        let response = reqwest::Client::new()
            .post(format!("http://{addr}/api/v1/quote"))
            .json(&quote_body(serde_json::json!({"validFor": 1800})))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let json: serde_json::Value = response.json().await.unwrap();
        assert_eq!(json["quote"]["costs"]["buyTokenAtaCosts"], cost.to_string());
        assert_eq!(json["quote"]["buyAmount"], (10_000_000 - cost).to_string());
    }
}

/// With several drivers configured, the best answer wins: the largest buy
/// amount for a sell order once each driver's own network fee and the buy
/// token account rent (2,220,240 lamports, a lamport an atom) come off it.
/// The larger raw answer loses to the fee it reports, and a driver that
/// reports no fee is charged none.
#[tokio::test]
async fn quote_picks_the_best_driver_answer() {
    let worse = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "5001000",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "2000000",
    }))
    .await;
    let better = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "5000000",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
    }))
    .await;
    let addr = spawn_server_with(Quoter::new(
        vec![
            format!("http://{worse}/").parse().unwrap(),
            format!("http://{better}/").parse().unwrap(),
            "http://127.0.0.1:1/".parse().unwrap(),
        ],
        Duration::from_secs(1),
    ))
    .await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&quote_body(serde_json::json!({"validFor": 1800})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["quote"]["buyAmount"], "2779760");
    assert_eq!(json["quote"]["costs"]["networkFees"], "0");
}

/// A `fast` quote answers with the best of the first `fast_results_required`
/// drivers to quote while a slower driver with a better price is still
/// running, is not stored and expires at once. The default quality waits for
/// every driver, so the slow one wins there.
#[tokio::test]
async fn quote_fast_answers_from_the_first_drivers() {
    let answer = |buy_amount: &str| {
        serde_json::json!({
            "sellAmount": "10000000",
            "buyAmount": buy_amount,
            "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        })
    };
    let worse = spawn_mock_driver(answer("5000000")).await;
    let better = spawn_mock_driver(answer("5100000")).await;
    let best_but_slow =
        spawn_mock_driver_after(Duration::from_millis(500), answer("9000000")).await;
    let addr = spawn_server_with(Quoter::new(
        [worse, better, best_but_slow]
            .iter()
            .map(|driver| format!("http://{driver}/").parse().unwrap())
            .collect(),
        Duration::from_secs(3),
    ))
    .await;

    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body["priceQuality"] = serde_json::json!("fast");
    let (status, json) = quote_json(addr, body).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(json["quote"]["buyAmount"], "2879760");
    assert_eq!(json["id"], serde_json::Value::Null);
    assert_eq!(json["expiration"], "1970-01-01T00:00:00Z");
    assert_eq!(json["verified"], false);

    let body = quote_body(serde_json::json!({"validFor": 1800}));
    let (status, json) = quote_json(addr, body).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(json["quote"]["buyAmount"], "6779760");
}

/// A driver answer for the `quote_body` sell, settling it for `buy_amount`
/// with the unsigned settlement transaction `signers` sign, the first as
/// the fee payer and the solver.
fn settling_driver_answer(
    buy_amount: &str,
    signers: &[solana_sdk::pubkey::Pubkey],
) -> serde_json::Value {
    let instructions: Vec<_> = signers
        .iter()
        .map(|signer| solana_system_interface::instruction::transfer(signer, &program_id(), 1))
        .collect();
    let message = solana_sdk::message::Message::new(&instructions, Some(&signers[0]));
    let transaction = solana_sdk::transaction::VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default(); signers.len()],
        message: solana_sdk::message::VersionedMessage::Legacy(message),
    };
    serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": buy_amount,
        "solver": signers[0].to_string(),
        "networkFee": "0",
        "transaction": base64::engine::general_purpose::STANDARD
            .encode(wincode::serialize(&transaction).unwrap()),
    })
}

/// An SPL Token mint `authority` can mint more of.
fn mintable_mint_json(authority: solana_sdk::pubkey::Pubkey) -> serde_json::Value {
    let mut data = vec![0; spl_token_interface::state::Mint::LEN];
    spl_token_interface::state::Mint {
        mint_authority: solana_sdk::program_option::COption::Some(authority),
        decimals: 6,
        is_initialized: true,
        ..Default::default()
    }
    .pack_into_slice(&mut data);
    solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 1_461_600,
        owner: spl_token_interface::ID,
        data,
        ..Default::default()
    })
}

/// An initialized SPL token account holding `amount`.
fn holding_json(owner: solana_sdk::pubkey::Pubkey, amount: u64) -> serde_json::Value {
    let mut data = vec![0; spl_token_interface::state::Account::LEN];
    spl_token_interface::state::Account {
        owner,
        amount,
        state: spl_token_interface::state::AccountState::Initialized,
        ..Default::default()
    }
    .pack_into_slice(&mut data);
    solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 2_039_280,
        owner: spl_token_interface::ID,
        data,
        ..Default::default()
    })
}

/// A bundle answer whose creation leg passes and whose settlement leg is
/// `settlement`.
fn bundle_json(settlement: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "context": { "slot": 1 },
        "value": { "transactionResults": [{ "err": null, "logs": [] }, settlement] },
    })
}

/// An order account recording `received` of its buy token.
fn order_json(received: u64) -> serde_json::Value {
    let mut data = vec![0; cow_settlement_interface::data::order::SIZE];
    cow_settlement_interface::data::order::OrderAccount::initialize(
        data.as_mut_slice(),
        0,
        false,
        0,
        received,
        &solana_sdk::pubkey::Pubkey::default(),
        &[0; cow_settlement_interface::data::intent::EncodedOrderIntent::SIZE],
    )
    .unwrap();
    solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 2_728_560,
        owner: program_id(),
        data,
        ..Default::default()
    })
}

/// A passing settlement leg: the watched accounts are the order, recording
/// the buy amount received, the sell buffer and the buy buffer, at `pre`
/// before and `post` after.
fn settled_json(pre: [u64; 3], post: [u64; 3]) -> serde_json::Value {
    let accounts = |[received, sell_buffer, buy_buffer]: [u64; 3]| {
        let owner = program_id();
        [
            order_json(received),
            holding_json(owner, sell_buffer),
            holding_json(owner, buy_buffer),
        ]
    };
    serde_json::json!({
        "err": null,
        "logs": [],
        "unitsConsumed": 100_000,
        "preExecutionAccounts": accounts(pre),
        "postExecutionAccounts": accounts(post),
    })
}

/// A verifier preferring verified quotes, with a 1% inaccuracy limit, over
/// mock nodes: `rpc` answers the account reads in queue order, `bundle` up to
/// two bundle simulations, `holders` the largest-holders lookup when given.
fn verifier(
    rpc: MocksMap,
    bundle: serde_json::Value,
    holders: Option<serde_json::Value>,
) -> Verifier {
    Verifier::new(
        SolanaRPC::new_mock_with_mocks_map(rpc),
        SolanaRPC::new_mock_with_mocks_map(MocksMap::from_iter([
            (cow_solana_rpc::SIMULATE_BUNDLE, bundle.clone()),
            (cow_solana_rpc::SIMULATE_BUNDLE, bundle),
        ])),
        holders.map(|largest| {
            SolanaRPC::new_mock_with_mocks(Mocks::from([(
                RpcRequest::GetTokenLargestAccounts,
                largest,
            )]))
        }),
        program_id(),
        0.01,
        configs::price_estimation::QuoteVerificationMode::Prefer,
    )
}

/// The mock account reads of a verification whose sell mint `authority` can
/// mint: the two mints, then the authority, a plain wallet.
fn mintable_reads(authority: solana_sdk::pubkey::Pubkey) -> MocksMap {
    MocksMap::from_iter([
        (
            RpcRequest::GetMultipleAccounts,
            solana_testlib::multiple_accounts_json([
                mintable_mint_json(authority),
                solana_testlib::mint_account_json(),
            ]),
        ),
        (
            RpcRequest::GetMultipleAccounts,
            solana_testlib::multiple_accounts_json([solana_testlib::account_json(
                &solana_sdk::account::Account {
                    lamports: 1_000_000_000,
                    ..Default::default()
                },
            )]),
        ),
    ])
}

async fn spawn_verifying_server(drivers: Vec<SocketAddr>, verifier: Verifier) -> SocketAddr {
    let api = Api {
        quoter: Quoter::new(
            drivers
                .iter()
                .map(|driver| format!("http://{driver}/").parse().unwrap())
                .collect(),
            Duration::from_secs(1),
        ),
        verifier: Some(verifier),
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    addr
}

/// Post `body` to the quote route and return the HTTP status and the parsed
/// body.
async fn quote_json(
    addr: SocketAddr,
    body: serde_json::Value,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

/// Post the `quote_body` sell and return the HTTP status and the parsed body.
async fn quote_verified(addr: SocketAddr) -> (reqwest::StatusCode, serde_json::Value) {
    quote_json(addr, quote_body(serde_json::json!({"validFor": 1800}))).await
}

/// The sell mint's authority mints the sell amount in the creation leg, the
/// settlement delivers the quoted amount and the buffers keep theirs: the
/// quote is verified. A second quote of the pair reuses the mints read for the
/// first, the only reads mocked.
#[tokio::test]
async fn quote_verified_by_a_passing_bundle_simulation() {
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let driver = spawn_mock_driver(settling_driver_answer("3461207", &[solver])).await;
    let verifier = verifier(
        mintable_reads(solana_sdk::pubkey::Pubkey::new_unique()),
        bundle_json(settled_json([0, 1_000, 5_000], [3_461_207, 1_000, 5_000])),
        None,
    );
    let addr = spawn_verifying_server(vec![driver], verifier).await;

    for _ in 0..2 {
        let (status, json) = quote_verified(addr).await;
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(json["verified"], true);
        assert_eq!(json["quote"]["buyAmount"], "1240967");
    }
}

/// A settlement that fails in simulation, or delivers less than it quoted,
/// leaves the quote as the driver gave it, unverified.
#[tokio::test]
async fn quote_whose_settlement_fails_or_underdelivers_is_unverified() {
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let failing = serde_json::json!({
        "err": { "InstructionError": [1, { "Custom": 1 }] },
        "logs": ["boom"],
    });
    for settlement in [
        failing,
        settled_json([0, 1_000, 5_000], [3_461_206, 1_000, 5_000]),
    ] {
        let driver = spawn_mock_driver(settling_driver_answer("3461207", &[solver])).await;
        let verifier = verifier(
            mintable_reads(solana_sdk::pubkey::Pubkey::new_unique()),
            bundle_json(settlement.clone()),
            None,
        );
        let addr = spawn_verifying_server(vec![driver], verifier).await;

        let (status, json) = quote_verified(addr).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{settlement}");
        assert_eq!(json["verified"], false);
        assert_eq!(json["quote"]["buyAmount"], "1240967");
    }
}

/// A settlement the buffers pay for, beyond the inaccuracy limit's share of
/// the amount, is dropped: with no other quote there is no liquidity.
#[tokio::test]
async fn quote_the_buffers_pay_for_is_dropped() {
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let driver = spawn_mock_driver(settling_driver_answer("3461207", &[solver])).await;
    let verifier = verifier(
        mintable_reads(solana_sdk::pubkey::Pubkey::new_unique()),
        bundle_json(settled_json(
            [0, 1_000, 5_000_000],
            [3_461_207, 1_000, 4_900_000],
        )),
        None,
    );
    let addr = spawn_verifying_server(vec![driver], verifier).await;

    let (status, json) = quote_verified(addr).await;
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(json["errorType"], "NoLiquidity");
}

/// Preferring verified quotes, a verified quote beats a better one whose
/// settlement signs as more than the solver, which no simulation can vouch
/// for.
#[tokio::test]
async fn quote_prefers_a_verified_answer_in_prefer_mode() {
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let unverifiable = spawn_mock_driver(settling_driver_answer(
        "5000000",
        &[solver, solana_sdk::pubkey::Pubkey::new_unique()],
    ))
    .await;
    let verifiable = spawn_mock_driver(settling_driver_answer("4000000", &[solver])).await;
    let verifier = verifier(
        mintable_reads(solana_sdk::pubkey::Pubkey::new_unique()),
        bundle_json(settled_json([0, 1_000, 5_000], [4_000_000, 1_000, 5_000])),
        None,
    );
    let addr = spawn_verifying_server(vec![unverifiable, verifiable], verifier).await;

    let (status, json) = quote_verified(addr).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(json["quote"]["buyAmount"], "1779760");
    assert_eq!(json["verified"], true);
}

/// With a verifier configured, `fast` and `optimal` quotes skip the
/// simulation: the answer stays unverified although the mocked settlement
/// would pass.
#[tokio::test]
async fn quote_fast_and_optimal_skip_verification() {
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let driver = spawn_mock_driver(settling_driver_answer("3461207", &[solver])).await;
    let verifier = verifier(
        mintable_reads(solana_sdk::pubkey::Pubkey::new_unique()),
        bundle_json(settled_json([0, 1_000, 5_000], [3_461_207, 1_000, 5_000])),
        None,
    );
    let addr = spawn_verifying_server(vec![driver], verifier).await;

    for quality in ["fast", "optimal"] {
        let mut body = quote_body(serde_json::json!({"validFor": 1800}));
        body["priceQuality"] = serde_json::json!(quality);
        let (status, json) = quote_json(addr, body).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{quality}");
        assert_eq!(json["verified"], false, "{quality}");
        assert_eq!(json["quote"]["buyAmount"], "1240967", "{quality}");
    }
}

/// A sell mint nobody can mint is funded by its largest wallet-owned holder,
/// read from the holders node. A PDA-owned holder funds nothing, and neither
/// does a missing holders node.
#[tokio::test]
async fn quote_selling_a_mint_nobody_can_mint_is_funded_by_its_largest_holder() {
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let holder = solana_sdk::pubkey::Pubkey::new_unique();
    let largest = serde_json::json!({
        "context": { "slot": 1 },
        "value": [{
            "address": holder.to_string(),
            "amount": "20000000",
            "decimals": 6,
            "uiAmount": 20.0,
            "uiAmountString": "20",
        }],
    });
    let wallet = solana_sdk::signature::Keypair::new().pubkey();
    let pool = solana_sdk::pubkey::Pubkey::find_program_address(&[b"pool"], &program_id()).0;
    for (holders, owner, verified) in [
        (Some(largest.clone()), wallet, true),
        (Some(largest), pool, false),
        (None, wallet, false),
    ] {
        let driver = spawn_mock_driver(settling_driver_answer("3461207", &[solver])).await;
        let reads = MocksMap::from_iter([
            (
                RpcRequest::GetMultipleAccounts,
                solana_testlib::multiple_accounts_json([
                    solana_testlib::mint_account_json(),
                    solana_testlib::mint_account_json(),
                ]),
            ),
            (
                RpcRequest::GetMultipleAccounts,
                solana_testlib::multiple_accounts_json([holding_json(owner, 20_000_000)]),
            ),
        ]);
        let verifier = verifier(
            reads,
            bundle_json(settled_json([0, 1_000, 5_000], [3_461_207, 1_000, 5_000])),
            holders,
        );
        let addr = spawn_verifying_server(vec![driver], verifier).await;

        let (status, json) = quote_verified(addr).await;
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(json["verified"], verified);
    }
}

/// A buy order keeps its buy amount and pulls the execution cost, priced in
/// the sell token, through the sell amount instead.
#[tokio::test]
async fn quote_charges_a_buy_order_on_the_sell_side() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "1234567",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let addr = spawn_server_with(Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    ))
    .await;

    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body.as_object_mut().unwrap().remove("sellAmountBeforeFee");
    body["kind"] = serde_json::json!("buy");
    body["buyAmountAfterFee"] = serde_json::json!("1234567");
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["quote"]["kind"], "buy");
    assert_eq!(json["quote"]["sellAmount"], "10000000");
    assert_eq!(json["quote"]["feeAmount"], "2226640");
    assert_eq!(json["quote"]["buyAmount"], "1234567");
    assert_eq!(
        json["quote"]["costs"],
        serde_json::json!({
            "token": body["sellToken"],
            "networkFees": "6400",
            "buyTokenAtaCosts": "2220240",
            "protocolFee": "0",
            "total": "2226640",
        })
    );
}

/// A `sellAmountAfterFee` request sells that amount, the fee goes on top and
/// covers the cut, so the route's full buy amount stays.
#[tokio::test]
async fn quote_sells_an_after_fee_amount_as_is() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let addr = spawn_server_with(Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    ))
    .await;

    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body.as_object_mut().unwrap().remove("sellAmountBeforeFee");
    body["sellAmountAfterFee"] = serde_json::json!("10000000");
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["quote"]["sellAmount"], "10000000");
    assert_eq!(json["quote"]["feeAmount"], "2226640");
    assert_eq!(json["quote"]["buyAmount"], "3461207");
}

/// With a volume fee, a `sellAmountAfterFee` quote takes it off the route's
/// buy amount, as on EVM: ten basis points of 3_461_207 are 3_461, which
/// leave 3_457_746. The fee on top stays the execution cost.
#[tokio::test]
async fn quote_takes_the_volume_fee_off_an_after_fee_quotes_buy_amount() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let api = Api {
        quoter: Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ),
        volume_fee: Some(VolumeFeeConfig {
            factor: Some(FeeFactor::new(0.001)),
            effective_from_timestamp: None,
        }),
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body.as_object_mut().unwrap().remove("sellAmountBeforeFee");
    body["sellAmountAfterFee"] = serde_json::json!("10000000");
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    let quote = &json["quote"];
    assert_eq!(quote["sellAmount"], "10000000");
    assert_eq!(quote["buyAmount"], "3457746");
    assert_eq!(quote["feeAmount"], "2226640");
    assert_eq!(quote["costs"]["protocolFee"], "3461");
    assert_eq!(quote["costs"]["total"], "2230101");
    assert_eq!(json["protocolFeeBps"], "10");
}

/// A sell order's fee converts the cut at both native prices: the buy token
/// at a lamport an atom, the sell token at two, so half as many atoms.
#[tokio::test]
async fn quote_converts_a_sell_orders_fee_at_both_native_prices() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let api = Api {
        quoter: Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ),
        prices: spawn_mock_autopilot(|mint| {
            Some(match mint {
                "So11111111111111111111111111111111111111112" => 2_000_000_000,
                _ => 1_000_000_000,
            })
        })
        .await,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&quote_body(serde_json::json!({"validFor": 1800})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["quote"]["feeAmount"], "1113320");
    assert_eq!(json["quote"]["sellAmount"], "8886680");
    assert_eq!(json["quote"]["buyAmount"], "1234567");
    assert_eq!(json["quote"]["costs"]["total"], "2226640");
}

/// A `sellAmountBeforeFee` amount the fee swallows is no quote, even when the
/// buy side absorbs the cut.
#[tokio::test]
async fn quote_rejects_a_sell_amount_under_its_fee() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "2000000",
        "buyAmount": "3461207",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
        "networkFee": "6400",
    }))
    .await;
    let addr = spawn_server_with(Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    ))
    .await;
    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body["sellAmountBeforeFee"] = serde_json::json!("2000000");
    let (status, kind) = post_quote(addr, body).await;
    assert_eq!(
        (status, kind.as_str()),
        (
            reqwest::StatusCode::BAD_REQUEST,
            "SellAmountDoesNotCoverFee"
        )
    );
}

/// A fill the execution cost swallows is no quote.
#[tokio::test]
async fn quote_rejects_a_fill_the_cost_swallows() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "1000",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
    }))
    .await;
    let addr = spawn_server_with(Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    ))
    .await;
    let (status, kind) = post_quote(addr, quote_body(serde_json::json!({"validFor": 1800}))).await;
    assert_eq!(
        (status, kind.as_str()),
        (
            reqwest::StatusCode::BAD_REQUEST,
            "SellAmountDoesNotCoverFee"
        )
    );
}

/// A sponsoring deployment reads the quoted mints and refuses one the
/// settlement program cannot move before asking any driver.
#[tokio::test]
async fn quote_rejects_mints_the_settlement_program_cannot_move() {
    let addr = spawn_sponsored_server_with(
        PgPool::connect_lazy("postgresql://").unwrap(),
        solana_sdk::pubkey::Pubkey::new_unique(),
        sponsored_mocks(
            true,
            accounts_response(&[None, Some(mint_account(spl_token_interface::ID))]),
        ),
    )
    .await;
    let (status, kind) = post_quote(addr, quote_body(serde_json::json!({"validFor": 1800}))).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "UnsupportedToken")
    );
}

/// Native SOL has no mint to read, and a failed mint lookup quotes unchecked:
/// both reach the drivers, a dead one here.
#[tokio::test]
async fn quote_checks_only_the_mints_it_can_read() {
    let mut native_buy = quote_body(serde_json::json!({"validFor": 1800}));
    // The default body sells wSOL, which for native SOL is the same token.
    native_buy["sellToken"] = serde_json::json!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
    native_buy["buyToken"] = serde_json::json!(
        cow_settlement_interface::data::intent::ENCODED_NATIVE_SOL_TRANSFER.to_string()
    );
    for (body, mints) in [
        (
            native_buy,
            accounts_response(&[Some(mint_account(spl_token_interface::ID))]),
        ),
        (
            quote_body(serde_json::json!({"validFor": 1800})),
            serde_json::json!("not an account list"),
        ),
    ] {
        let addr = spawn_sponsored_server_with(
            PgPool::connect_lazy("postgresql://").unwrap(),
            solana_sdk::pubkey::Pubkey::new_unique(),
            sponsored_mocks(true, mints),
        )
        .await;
        let (status, kind) = post_quote(addr, body).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::NOT_FOUND, "NoLiquidity")
        );
    }
}

/// A token the autopilot cannot price answers no liquidity even when a
/// driver quotes the pair: an order on it would never enter an auction.
#[tokio::test]
async fn quote_without_a_native_price_is_no_liquidity() {
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "1234567",
        "solver": "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB",
    }))
    .await;
    let api = Api {
        quoter: Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ),
        prices: spawn_mock_autopilot(|_| None).await,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    let (status, kind) = post_quote(addr, quote_body(serde_json::json!({"validFor": 1800}))).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::NOT_FOUND, "NoLiquidity")
    );
}

/// Every driver failure reads as no liquidity, mirroring the EVM mapping of
/// estimator errors.
#[tokio::test]
async fn quote_without_a_route_is_no_liquidity() {
    let addr = spawn_server().await;
    let (status, kind) = post_quote(addr, quote_body(serde_json::json!({"validFor": 1800}))).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::NOT_FOUND, "NoLiquidity")
    );
}

/// The keccak256 of `{}`, the hash the EVM orderbook names the empty document
/// by.
const EMPTY_APP_DATA_HASH: &str =
    "0xb48d38f93eaa084033fc5970bf96e559c33c4cdc07d889ab00b4d63f9590739d";

/// The quote parses app data like order creation: a document passes on to
/// the (dead) driver, a hash that disagrees with it is refused, and so is
/// `appDataHash` alone.
#[tokio::test]
async fn quote_checks_the_app_data_forms() {
    let addr = spawn_server().await;
    let other = format!("0x{}", "11".repeat(32));
    for (app_data, app_data_hash, expected) in [
        (
            Some("{}"),
            None,
            (reqwest::StatusCode::NOT_FOUND, "NoLiquidity"),
        ),
        (
            Some("{}"),
            Some(other.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, "AppDataHashMismatch"),
        ),
        (
            None,
            Some(EMPTY_APP_DATA_HASH),
            (reqwest::StatusCode::BAD_REQUEST, "InvalidRequestBody"),
        ),
    ] {
        let mut body = quote_body(serde_json::json!({"validFor": 1800}));
        if let Some(app_data) = app_data {
            body["appData"] = serde_json::json!(app_data);
        }
        if let Some(app_data_hash) = app_data_hash {
            body["appDataHash"] = serde_json::json!(app_data_hash);
        }
        let (status, kind) = post_quote(addr, body).await;
        assert_eq!(
            (status, kind.as_str()),
            expected,
            "{app_data:?} {app_data_hash:?}"
        );
    }
}

/// The stored quote is the route, whatever amount form the request names:
/// the fee an after-fee sell or a buy pays on top stays out of it.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_quote_stores_the_route_without_the_fee_on_top() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query("TRUNCATE solana.quotes")
        .execute(&pool)
        .await
        .unwrap();
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "10000000",
        "solver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
    }))
    .await;
    let api = Api {
        pool: pool.clone(),
        quoter: Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ),
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });

    let mut after_fee = quote_body(serde_json::json!({"validFor": 1800}));
    after_fee
        .as_object_mut()
        .unwrap()
        .remove("sellAmountBeforeFee");
    let mut buy = after_fee.clone();
    after_fee["sellAmountAfterFee"] = serde_json::json!("10000000");
    buy["kind"] = serde_json::json!("buy");
    buy["buyAmountAfterFee"] = serde_json::json!("10000000");
    for body in [after_fee, buy] {
        let (status, json) = quote_json(addr, body).await;
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(json["quote"]["sellAmount"], "10000000");
        assert_eq!(json["quote"]["feeAmount"], "2220240");
        assert_eq!(json["quote"]["buyAmount"], "10000000");
    }

    let stored: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT kind::text, sell_amount::text, buy_amount::text FROM solana.quotes ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let route = |kind: &str| {
        (
            kind.to_owned(),
            "10000000".to_owned(),
            "10000000".to_owned(),
        )
    };
    assert_eq!(stored, [route("sell"), route("buy")]);
}

/// The winning route lands in `solana.quotes` as its driver quoted it, with
/// its network fee and the native prices apart, and its id comes back. The
/// answer is that route net of the cost: the fee and the rent, half an atom
/// a lamport at the buy token's price.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_quote_is_persisted() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query("TRUNCATE solana.quotes")
        .execute(&pool)
        .await
        .unwrap();
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "10000000",
        "solver": solver.to_string(),
        "networkFee": "6400",
    }))
    .await;
    let sell: solana_sdk::pubkey::Pubkey = "So11111111111111111111111111111111111111112"
        .parse()
        .unwrap();
    let buy: solana_sdk::pubkey::Pubkey = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        .parse()
        .unwrap();
    let api = Api {
        pool: pool.clone(),
        quoter: Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        ),
        prices: spawn_mock_autopilot(move |mint| {
            Some(if mint == sell.to_string() {
                1_000_000_000
            } else {
                2_000_000_000
            })
        })
        .await,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/quote"))
        .json(&quote_body(serde_json::json!({"validFor": 1800})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    let id = json["id"].as_i64().unwrap();
    // 10000000 less the 3200 fee and the 1110120 rent.
    assert_eq!(json["quote"]["buyAmount"], "8886680");

    type Row = (
        i64,
        Vec<u8>,
        Vec<u8>,
        String,
        String,
        String,
        Vec<u8>,
        chrono::DateTime<chrono::Utc>,
    );
    let row: Row = sqlx::query_as(
        "SELECT id, sell_token, buy_token, sell_amount::text, buy_amount::text, kind::text, \
         solver, expiration_timestamp FROM solana.quotes",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.0, id);
    assert_eq!(row.1, sell.to_bytes());
    assert_eq!(row.2, buy.to_bytes());
    assert_eq!(row.3, "10000000");
    assert_eq!(row.4, "10000000");
    assert_eq!(row.5, "sell");
    assert_eq!(row.6, solver.to_bytes());
    // The stored expiry is the answered one, up to timestamptz rounding.
    let answered: chrono::DateTime<chrono::Utc> =
        json["expiration"].as_str().unwrap().parse().unwrap();
    assert!((row.7 - answered).num_milliseconds().abs() <= 1);
    let cost: (String, String, String, bool) = sqlx::query_as(
        "SELECT network_fee::text, sell_token_price::text, buy_token_price::text, verified FROM \
         solana.quotes",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        cost,
        (
            "6400".to_owned(),
            "1000000000".to_owned(),
            "2000000000".to_owned(),
            false
        )
    );
}

/// Parameter validation of the trades endpoint short-circuits before any
/// database access.
#[tokio::test]
async fn trades_rejects_an_invalid_limit() {
    let addr = spawn_server().await;
    let uid = "11".repeat(32);
    for limit in ["0", "1001"] {
        let response = reqwest::Client::new()
            .get(format!(
                "http://{addr}/api/v2/trades?orderUid={uid}&limit={limit}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let json: serde_json::Value = response.json().await.unwrap();
        assert_eq!(json["errorType"], "InvalidLimit");
    }
}

/// A settled trade lists the protocol fees its auction recorded, each with
/// the policy that took it, in application order.
#[tokio::test]
#[ignore = "needs a local database"]
async fn solana_db_trades_return_the_executed_protocol_fees() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.orders, solana.trades, solana.settlements, solana.fee_policies, \
         solana.order_execution, solana.order_quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let uid = [0x11; 32];
    sqlx::query(
        "INSERT INTO solana.orders (uid, owner, sell_token, buy_token, sell_token_account, \
         buy_token_account, sell_amount, buy_amount, valid_to, kind, partially_fillable, \
         app_data, creation_timestamp, order_pda) VALUES ($1, $2, $2, $3, $2, $2, 1000, 500, \
         4294967295, 'sell', false, $2, now(), $1)",
    )
    .bind(ByteArray(uid))
    .bind(ByteArray([0xAA; 32]))
    .bind(ByteArray([0x22; 32]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO solana.trades (tx_signature, instruction_index, order_uid, sell_amount, \
         buy_amount, fee_amount, slot) VALUES ($1, 0, $2, 1000, 600, 0, 42)",
    )
    .bind(ByteArray([9; 64]))
    .bind(ByteArray(uid))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO solana.settlements (slot, tx_signature, instruction_index, solver, \
         auction_id) VALUES (42, $1, 0, $2, 7)",
    )
    .bind(ByteArray([9; 64]))
    .bind(ByteArray([0xCC; 32]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO solana.fee_policies (auction_id, order_uid, kind, surplus_factor, \
         surplus_max_volume_factor, volume_factor) VALUES (7, $1, 'surplus', 0.5, 0.9, NULL), (7, \
         $1, 'volume', NULL, NULL, 0.002)",
    )
    .bind(ByteArray(uid))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO solana.order_execution (order_uid, auction_id, protocol_fee_tokens, \
         protocol_fee_amounts) VALUES ($1, 7, ARRAY[$2, $2], '{40, 1}')",
    )
    .bind(ByteArray(uid))
    .bind(ByteArray([0x22; 32]))
    .execute(&pool)
    .await
    .unwrap();
    let api = Api {
        pool,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    tokio::spawn(async move { api.serve(listener, CancellationToken::new()).await.unwrap() });

    let json: serde_json::Value = reqwest::Client::new()
        .get(format!(
            "http://{addr}/api/v2/trades?orderUid=0x{}",
            "11".repeat(32)
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = "3JF3sEqM796hk5WFqA6EtmEwJQ9quALszsfJyvXNQKy3";
    assert_eq!(
        json[0]["executedProtocolFees"],
        serde_json::json!([
            {
                "policy": { "surplus": { "factor": 0.5, "maxVolumeFactor": 0.9 } },
                "amount": "40",
                "token": token,
            },
            {
                "policy": { "volume": { "factor": 0.002 } },
                "amount": "1",
                "token": token,
            },
        ])
    );
}

/// Parameter validation of the account orders endpoint short-circuits before
/// any database access.
#[tokio::test]
async fn account_orders_rejects_bad_parameters() {
    let addr = spawn_server().await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("http://{addr}/api/v1/account/not-a-pubkey/orders"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["errorType"], "InvalidOwner");

    let response = client
        .get(format!(
            "http://{addr}/api/v1/account/9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB/orders?limit=0"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["errorType"], "LIMIT_OUT_OF_BOUNDS");
}

/// A sponsored-placement server: a fixed funder pubkey, the interface's
/// default settlement program, and a mock RPC answering the blockhash and
/// height probes and the account lookup with two classic SPL Token mints.
/// The lookup answers no sell token account, so only an order whose bundle
/// creates it passes the account checks.
async fn spawn_sponsored_server(
    pool: PgPool,
    funder: solana_sdk::pubkey::Pubkey,
    blockhash_valid: bool,
) -> SocketAddr {
    spawn_sponsored_server_with(
        pool,
        funder,
        sponsored_mocks(blockhash_valid, classic_mints()),
    )
    .await
}

/// A sponsored-placement server whose account lookup answers `intent`'s
/// order: its [`classic_lookup`].
async fn spawn_placing_server(
    pool: PgPool,
    funder: solana_sdk::pubkey::Pubkey,
    blockhash_valid: bool,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> SocketAddr {
    spawn_sponsored_server_with(
        pool,
        funder,
        sponsored_mocks(blockhash_valid, classic_lookup(intent)),
    )
    .await
}

/// The mock blockhash probe answers "expired", and that probe is the first
/// gate after the account checks, so an order rejected with this kind passed
/// every check before it without the request reaching the database.
const PASSED_ACCOUNT_CHECKS: &str = "BlockhashExpired";

/// The mock RPC answers to the blockhash and height probes, and `accounts`
/// to the order account lookup, a `getMultipleAccounts` response.
fn sponsored_mocks(blockhash_valid: bool, accounts: serde_json::Value) -> Mocks {
    Mocks::from([
        (
            RpcRequest::IsBlockhashValid,
            serde_json::json!({
                "context": { "slot": 1u64, "apiVersion": "2.0.0" },
                "value": blockhash_valid,
            }),
        ),
        (RpcRequest::GetBlockHeight, serde_json::json!(100u64)),
        (RpcRequest::GetMultipleAccounts, accounts),
    ])
}

/// A sponsored-placement server whose mock RPC answers from `mocks` and
/// whose only driver has no route, so an order quoted afresh lands without a
/// quote.
async fn spawn_sponsored_server_with(
    pool: PgPool,
    funder: solana_sdk::pubkey::Pubkey,
    mocks: Mocks,
) -> SocketAddr {
    let driver = spawn_routeless_driver().await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    spawn_sponsored_quoting_server(pool, funder, mocks, quoter).await
}

/// A sponsored-placement server whose mock RPC answers from `mocks` and
/// whose fresh quotes ask `quoter`.
async fn spawn_sponsored_quoting_server(
    pool: PgPool,
    funder: solana_sdk::pubkey::Pubkey,
    mocks: Mocks,
    quoter: Quoter,
) -> SocketAddr {
    spawn_sponsored_server_over(pool, funder, SolanaRPC::new_mock_with_mocks(mocks), quoter).await
}

/// A sponsored-placement server reading the chain through `rpc`, whose fresh
/// quotes ask `quoter`.
async fn spawn_sponsored_server_over(
    pool: PgPool,
    funder: solana_sdk::pubkey::Pubkey,
    rpc: SolanaRPC,
    quoter: Quoter,
) -> SocketAddr {
    let api = Api {
        pool,
        quoter,
        sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
            funder,
            settlement_program: program_id(),
            rpc,
            max_priority_fee_lamports: 100_000,
            mints: Default::default(),
            blockhash_catch_up: Duration::ZERO,
        }),
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    addr
}

/// A plain mint in the base layout both token programs share, owned by
/// `program`.
fn mint_account(program: solana_sdk::pubkey::Pubkey) -> solana_sdk::account::Account {
    solana_sdk::account::Account {
        owner: program,
        ..solana_testlib::classic_mint(6)
    }
}

/// A `getMultipleAccounts` response listing `accounts` in request order,
/// `None` for a missing account.
fn accounts_response(accounts: &[Option<solana_sdk::account::Account>]) -> serde_json::Value {
    solana_testlib::multiple_accounts_json(accounts.iter().map(|account| {
        account
            .as_ref()
            .map_or(serde_json::Value::Null, solana_testlib::account_json)
    }))
}

/// The account lookup of an order selling and buying classic SPL Token mints.
fn classic_mints() -> serde_json::Value {
    let mint = Some(mint_account(spl_token_interface::ID));
    accounts_response(&[mint.clone(), mint])
}

/// The account lookup of `intent`'s order selling and buying classic SPL Token
/// mints, with nothing at the Clock sysvar or the buy token account.
fn classic_lookup(
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> serde_json::Value {
    let mint = Some(mint_account(spl_token_interface::ID));
    with_sell_account(accounts_response(&[mint.clone(), mint, None, None]), intent)
}

/// `lookup`, answering the order account lookup up to the buy token account
/// or wallet, followed by `intent`'s sell token account: an initialized
/// account of its sell mint that its owner owns, holding the sell amount and
/// allowing the settlement state PDA all of it.
fn with_sell_account(
    mut lookup: serde_json::Value,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> serde_json::Value {
    let sell_amount = intent.sell_amount.get();
    lookup["value"]
        .as_array_mut()
        .unwrap()
        .push(sell_account_json(
            &intent.sell.mint,
            &intent.owner,
            sell_amount,
            sell_amount,
        ));
    lookup
}

/// `owner`'s initialized SPL Token account of `mint`, holding `amount` and
/// allowing the settlement state PDA `allowance`.
fn sell_account_json(
    mint: &solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::pubkey::Pubkey,
    amount: u64,
    allowance: u64,
) -> serde_json::Value {
    let mut data = vec![0; spl_token_interface::state::Account::LEN];
    spl_token_interface::state::Account {
        mint: *mint,
        owner: *owner,
        amount,
        delegate: Some(state_pda()).into(),
        delegated_amount: allowance,
        state: spl_token_interface::state::AccountState::Initialized,
        ..Default::default()
    }
    .pack_into_slice(&mut data);
    solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 2_039_280,
        owner: spl_token_interface::ID,
        data,
        ..Default::default()
    })
}

/// The order intent a sponsored transaction carries. `native` sells SOL
/// through the wSOL mint with real associated token accounts, so preparation
/// steps can accompany the transaction.
fn sponsored_intent(
    owner: solana_sdk::pubkey::Pubkey,
    native: bool,
) -> cow_settlement_interface::data::intent::OrderIntent {
    let buy_mint = solana_sdk::pubkey::Pubkey::new_from_array([0x55; 32]);
    let (sell_mint, sell_token_account, buy_token_account) = if native {
        let sell_mint = spl_token_interface::native_mint::ID;
        (sell_mint, ata(owner, sell_mint), ata(owner, buy_mint))
    } else {
        (
            solana_sdk::pubkey::Pubkey::new_from_array([0x66; 32]),
            solana_sdk::pubkey::Pubkey::new_from_array([0x33; 32]),
            ata(owner, buy_mint),
        )
    };
    cow_settlement_interface::data::intent::OrderIntent {
        owner,
        sell: cow_settlement_interface::data::intent::TokenAsset {
            mint: sell_mint,
            token_account: sell_token_account,
        },
        buy: cow_settlement_interface::data::intent::Asset::TokenProgram(
            cow_settlement_interface::data::intent::TokenAsset {
                mint: buy_mint,
                token_account: buy_token_account,
            },
        ),
        sell_amount: std::num::NonZeroU64::new(1_000).unwrap(),
        buy_amount: std::num::NonZeroU64::new(2_000).unwrap(),
        valid_to: u32::try_from(chrono::Utc::now().timestamp() + 3600).unwrap(),
        flags: cow_settlement_interface::data::intent::Flags {
            kind: cow_settlement_interface::data::intent::OrderKind::Sell,
            partially_fillable: false,
        },
        app_data: [0; 32],
    }
}

/// A sponsored intent buying `buy_amount` lamports of native SOL into the
/// owner's wallet.
fn native_buy_intent(
    owner: solana_sdk::pubkey::Pubkey,
    buy_amount: u64,
) -> cow_settlement_interface::data::intent::OrderIntent {
    let mut intent = sponsored_intent(owner, false);
    intent.buy = cow_settlement_interface::data::intent::Asset::Native(owner);
    intent.buy_amount = std::num::NonZeroU64::new(buy_amount).unwrap();
    intent
}

/// The owner's associated token account for `mint` under the SPL Token
/// program.
fn ata(
    owner: solana_sdk::pubkey::Pubkey,
    mint: solana_sdk::pubkey::Pubkey,
) -> solana_sdk::pubkey::Pubkey {
    spl_associated_token_account_interface::address::get_associated_token_address_with_program_id(
        &owner,
        &mint,
        &spl_token_interface::ID,
    )
}

/// The settlement program the tests run against: not the id the interface
/// crate was compiled for, so a crate constant leaking into a check fails.
fn program_id() -> solana_sdk::pubkey::Pubkey {
    solana_sdk::pubkey::Pubkey::new_from_array([0x53; 32])
}

/// The settlement state PDA delegations must target.
fn state_pda() -> solana_sdk::pubkey::Pubkey {
    solana_sdk::pubkey::Pubkey::find_program_address(
        &cow_settlement_interface::pda::state::STATE_PDA_SEEDS,
        &program_id(),
    )
    .0
}

/// The full whitelisted preparation prefix for a native-sell intent: create
/// the wSOL account (the owner pays its rent, as placement requires), fund
/// it, sync it, delegate it.
fn full_preparations(
    owner: solana_sdk::pubkey::Pubkey,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> Vec<solana_sdk::instruction::Instruction> {
    vec![
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &owner,
            &owner,
            &intent.sell.mint,
            &spl_token_interface::ID,
        ),
        solana_system_interface::instruction::transfer(&owner, &intent.sell.token_account, 1_000),
        spl_token_interface::instruction::sync_native(
            &spl_token_interface::ID,
            &intent.sell.token_account,
        )
        .unwrap(),
        spl_token_interface::instruction::approve(
            &spl_token_interface::ID,
            &intent.sell.token_account,
            &state_pda(),
            &owner,
            &[],
            1_000,
        )
        .unwrap(),
    ]
}

/// A partially signed sponsored creation transaction: the given preparation
/// instructions in front of `CreateOrder`, the owner signed, the fee payer
/// slot (the funder) left as a placeholder.
fn creation_tx(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
    preparations: Vec<solana_sdk::instruction::Instruction>,
    sign: bool,
) -> String {
    creation_tx_wrapped(funder, owner, intent, preparations, Vec::new(), sign)
}

/// A creation bundle carrying `trailing` instructions after `CreateOrder`,
/// the shape a wallet produces when it appends its own compute budget.
fn creation_tx_wrapped(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
    preparations: Vec<solana_sdk::instruction::Instruction>,
    trailing: Vec<solana_sdk::instruction::Instruction>,
    sign: bool,
) -> String {
    let mut instructions = preparations;
    instructions.push(create_order(funder, owner.pubkey(), intent));
    instructions.extend(trailing);
    signed_creation_tx(funder, owner, instructions, sign)
}

/// The `CreateOrder` instruction creating `intent` for `owner` at the
/// funder's expense.
fn create_order(
    funder: solana_sdk::pubkey::Pubkey,
    owner: solana_sdk::pubkey::Pubkey,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> solana_sdk::instruction::Instruction {
    cow_settlement_client::instruction::CreateOrder {
        program_id: program_id(),
        owner,
        created_by: funder,
        intent,
    }
    .into()
}

/// `instructions` as a creation transaction with the funder as fee payer and
/// the owner signed when `sign`.
fn signed_creation_tx(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
    instructions: Vec<solana_sdk::instruction::Instruction>,
    sign: bool,
) -> String {
    let message = solana_sdk::message::Message::new_with_blockhash(
        &instructions,
        Some(&funder),
        &solana_sdk::hash::Hash::new_unique(),
    );
    let signers = usize::from(message.header.num_required_signatures);
    let serialized = message.serialize();
    let mut signatures = vec![solana_sdk::signature::Signature::default(); signers];
    if sign {
        let keys = &message.account_keys;
        for (index, key) in keys.iter().take(signers).enumerate() {
            if *key == owner.pubkey() {
                signatures[index] = owner.sign_message(&serialized);
            }
        }
    }
    let tx = solana_sdk::transaction::VersionedTransaction {
        signatures,
        message: solana_sdk::message::VersionedMessage::Legacy(message),
    };
    base64::prelude::BASE64_STANDARD.encode(wincode::serialize(&tx).unwrap())
}

/// The buy-account creation step for the intent.
fn destination_creation(
    funder: solana_sdk::pubkey::Pubkey,
    owner: solana_sdk::pubkey::Pubkey,
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> solana_sdk::instruction::Instruction {
    spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
        &funder,
        &owner,
        &buy_mint(intent),
        &spl_token_interface::ID,
    )
}

/// The intent's buy mint. A native SOL buy has none, so it panics.
fn buy_mint(
    intent: &cow_settlement_interface::data::intent::OrderIntent,
) -> solana_sdk::pubkey::Pubkey {
    let cow_settlement_interface::data::intent::Asset::TokenProgram(buy) = &intent.buy else {
        panic!("a native SOL buy has no mint");
    };
    buy.mint
}

/// A sponsored creation transaction with an arbitrary SPL sell and no
/// preparation steps in front of `CreateOrder`.
fn sponsored_creation_tx(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
    sign: bool,
) -> String {
    let intent = sponsored_intent(owner.pubkey(), false);
    creation_tx(funder, owner, &intent, vec![], sign)
}

/// A well-formed bundle whose priority fee is above the sponsored ceiling.
/// Neither factor is outlandish alone, the product is: 500000 micro-lamports
/// over the compute ceiling comes to 700000 lamports.
fn overpriced_creation_tx(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
) -> String {
    let intent = sponsored_intent(owner.pubkey(), false);
    creation_tx_wrapped(
        funder,
        owner,
        &intent,
        vec![],
        vec![
            solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_price(
                500_000,
            ),
            solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                1_400_000,
            ),
        ],
        true,
    )
}

/// The sponsored creation as a v1 message: its 5 SOL priority fee sits in the
/// message config, where no compute-budget instruction shows it.
fn v1_creation_tx(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
) -> String {
    use solana_sdk::message::{VersionedMessage, v1};
    let intent = sponsored_intent(owner.pubkey(), false);
    let instructions = [create_order(funder, owner.pubkey(), &intent)];
    let message = VersionedMessage::V1(
        v1::Message::try_compile_with_config(
            &funder,
            &instructions,
            solana_sdk::hash::Hash::new_unique(),
            v1::TransactionConfig::empty().with_priority_fee(5_000_000_000),
        )
        .unwrap(),
    );
    let serialized = message.serialize();
    let signers = usize::from(message.header().num_required_signatures);
    let signatures = message.static_account_keys()[..signers]
        .iter()
        .map(|key| {
            if *key == owner.pubkey() {
                owner.sign_message(&serialized)
            } else {
                solana_sdk::signature::Signature::default()
            }
        })
        .collect();
    let tx = solana_sdk::transaction::VersionedTransaction {
        signatures,
        message,
    };
    base64::prelude::BASE64_STANDARD.encode(wincode::serialize(&tx).unwrap())
}

/// A Lighthouse instruction over one account, the shape Phantom injects.
fn lighthouse(
    discriminator: u8,
    account: solana_sdk::pubkey::Pubkey,
) -> solana_sdk::instruction::Instruction {
    solana_sdk::instruction::Instruction::new_with_bytes(
        solana_sdk::pubkey::Pubkey::from_str_const("L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95"),
        &[discriminator],
        vec![solana_sdk::instruction::AccountMeta::new_readonly(
            account, false,
        )],
    )
}

/// A bundle carrying a Lighthouse instruction outside the assertion range:
/// `MemoryWrite`, which funds an account from a payer the template cannot
/// vouch for.
fn lighthouse_memory_creation_tx(
    funder: solana_sdk::pubkey::Pubkey,
    owner: &solana_sdk::signer::keypair::Keypair,
) -> String {
    let intent = sponsored_intent(owner.pubkey(), false);
    creation_tx_wrapped(
        funder,
        owner,
        &intent,
        vec![],
        // Discriminator 0 is `MemoryWrite`.
        vec![lighthouse(0, owner.pubkey())],
        true,
    )
}

async fn post_order(addr: SocketAddr, transaction: String) -> (reqwest::StatusCode, String) {
    post_order_body(
        addr,
        serde_json::json!({ "partiallySignedTx": transaction }),
    )
    .await
}

async fn post_order_body(
    addr: SocketAddr,
    body: serde_json::Value,
) -> (reqwest::StatusCode, String) {
    let (status, json) = post_order_response(addr, body).await;
    (
        status,
        json["errorType"].as_str().unwrap_or_default().to_owned(),
    )
}

async fn post_order_response(
    addr: SocketAddr,
    body: serde_json::Value,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

/// A banned account gets no quote and no sponsored placement, as the owner
/// and as the receiver. The check runs before any database access.
#[tokio::test]
async fn banned_accounts_are_refused() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let banned = solana_sdk::signer::keypair::Keypair::new();
    let api = Api {
        sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
            funder,
            settlement_program: program_id(),
            rpc: SolanaRPC::new_mock_with_mocks(sponsored_mocks(true, classic_mints())),
            max_priority_fee_lamports: 100_000,
            mints: Default::default(),
            blockhash_catch_up: Duration::ZERO,
        }),
        banned_users: Arc::new(BannedUsers::from_set([banned.pubkey()].into())),
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    let forbidden = (reqwest::StatusCode::FORBIDDEN, "Forbidden".to_owned());

    let mut banned_from = quote_body(serde_json::json!({"validFor": 1800}));
    banned_from["from"] = serde_json::json!(banned.pubkey().to_string());
    assert_eq!(post_quote(addr, banned_from).await, forbidden);
    let mut banned_receiver = quote_body(serde_json::json!({"validFor": 1800}));
    banned_receiver["receiver"] = serde_json::json!(banned.pubkey().to_string());
    assert_eq!(post_quote(addr, banned_receiver).await, forbidden);

    let banned_owner = sponsored_creation_tx(funder, &banned, true);
    assert_eq!(post_order(addr, banned_owner).await, forbidden);
    let banned_receiver = serde_json::json!({
        "partiallySignedTx": sponsored_creation_tx(funder, &owner, true),
        "receiver": banned.pubkey().to_string(),
    });
    assert_eq!(post_order_body(addr, banned_receiver).await, forbidden);
}

/// A quote is refused when its `receiver` is a token account of a banned
/// wallet. The token account of a wallet that is not banned passes the check.
#[tokio::test]
async fn quotes_into_token_accounts_of_banned_wallets_are_refused() {
    let banned = solana_sdk::pubkey::Pubkey::new_unique();
    let allowed = solana_sdk::pubkey::Pubkey::new_unique();
    let mint = solana_sdk::pubkey::Pubkey::new_unique();
    for (wallet, refused) in [(banned, true), (allowed, false)] {
        let accounts =
            solana_testlib::multiple_accounts_json([solana_testlib::token_account_json(
                &mint, &wallet,
            )]);
        let api = Api {
            sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
                funder: solana_sdk::pubkey::Pubkey::new_unique(),
                settlement_program: program_id(),
                rpc: SolanaRPC::new_mock_with_mocks(sponsored_mocks(true, accounts)),
                max_priority_fee_lamports: 100_000,
                mints: Default::default(),
                blockhash_catch_up: Duration::ZERO,
            }),
            banned_users: Arc::new(BannedUsers::from_set([banned].into())),
            ..mock_api().await
        };
        let (listener, addr) = api.bind().await.unwrap();
        let shutdown = CancellationToken::new();
        tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
        let mut body = quote_body(serde_json::json!({"validFor": 1800}));
        body["receiver"] = serde_json::json!(solana_sdk::pubkey::Pubkey::new_unique().to_string());
        let (status, _) = post_quote(addr, body).await;
        assert_eq!(
            status == reqwest::StatusCode::FORBIDDEN,
            refused,
            "{wallet}"
        );
    }
}

/// A placement is refused when a banned wallet gets the payout, also when
/// the owner and the receiver are not banned: a banned wallet owns the
/// existing buy token account, the buy token account itself is banned, or a
/// native SOL buy pays a banned wallet. The same accounts of a wallet that is
/// not banned pass the account checks.
#[tokio::test]
async fn banned_payout_wallets_are_refused() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let banned = solana_sdk::pubkey::Pubkey::new_unique();
    let allowed = solana_sdk::pubkey::Pubkey::new_unique();
    let forbidden = (reqwest::StatusCode::FORBIDDEN, "Forbidden".to_owned());
    let passed = (
        reqwest::StatusCode::BAD_REQUEST,
        PASSED_ACCOUNT_CHECKS.to_owned(),
    );

    let token_buy = sponsored_intent(owner.pubkey(), false);
    let mint = buy_mint(&token_buy);
    let mut foreign_account = token_buy.clone();
    foreign_account.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint,
            token_account: solana_sdk::pubkey::Pubkey::new_unique(),
        },
    );
    let mut banned_account = foreign_account.clone();
    banned_account.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint,
            token_account: banned,
        },
    );
    // The lookup reads the sell mint, the buy mint, the Clock sysvar, then
    // the buy token account.
    let token_lookup = |wallet| {
        let mint = solana_testlib::account_json(&mint_account(spl_token_interface::ID));
        solana_testlib::multiple_accounts_json([
            mint.clone(),
            mint,
            serde_json::Value::Null,
            solana_testlib::token_account_json(&buy_mint(&token_buy), &wallet),
        ])
    };
    let native_buy = |wallet| {
        let mut intent = native_buy_intent(owner.pubkey(), 1_000_000_000);
        intent.buy = cow_settlement_interface::data::intent::Asset::Native(wallet);
        intent
    };
    // The lookup reads the sell mint, the Clock sysvar, then the wallet.
    let native_lookup = accounts_response(&[
        Some(mint_account(spl_token_interface::ID)),
        None,
        Some(solana_sdk::account::Account {
            lamports: 2_039_280,
            owner: solana_system_interface::program::ID,
            ..Default::default()
        }),
    ]);

    for (name, intent, accounts, expected) in [
        (
            "token account of a banned wallet",
            foreign_account.clone(),
            token_lookup(banned),
            &forbidden,
        ),
        (
            "banned token account of a wallet that is not banned",
            banned_account,
            token_lookup(allowed),
            &forbidden,
        ),
        (
            "token account of a wallet that is not banned",
            foreign_account,
            token_lookup(allowed),
            &passed,
        ),
        (
            "native SOL buy into a banned wallet",
            native_buy(banned),
            native_lookup.clone(),
            &forbidden,
        ),
        (
            "native SOL buy into a wallet that is not banned",
            native_buy(allowed),
            native_lookup.clone(),
            &passed,
        ),
    ] {
        let api = Api {
            sponsoring: Some(solana_orderbook::infra::api::Sponsoring {
                funder,
                settlement_program: program_id(),
                rpc: SolanaRPC::new_mock_with_mocks(sponsored_mocks(
                    false,
                    with_sell_account(accounts, &intent),
                )),
                max_priority_fee_lamports: 100_000,
                mints: Default::default(),
                blockhash_catch_up: Duration::ZERO,
            }),
            banned_users: Arc::new(BannedUsers::from_set([banned].into())),
            ..mock_api().await
        };
        let (listener, addr) = api.bind().await.unwrap();
        let shutdown = CancellationToken::new();
        tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
        let transaction = creation_tx(funder, &owner, &intent, vec![], true);
        assert_eq!(&post_order(addr, transaction).await, expected, "{name}");
    }
}

/// Placement validation runs before any database access: every rejection
/// here answers without a live pool.
#[tokio::test]
async fn create_order_rejects_invalid_submissions() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();

    // The feature is off without sponsoring config.
    let plain = spawn_server().await;
    let (status, kind) = post_order(plain, "AAAA".to_owned()).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "SponsoringDisabled")
    );

    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    for (transaction, expected) in [
        ("bm90IGEgdHg=".to_owned(), "InvalidTransaction"),
        // The owner as fee payer: the funder must front the fees.
        (
            sponsored_creation_tx(owner.pubkey(), &owner, true),
            "WrongFeePayer",
        ),
        // Nobody signed: the owner's signature is required.
        (
            sponsored_creation_tx(funder, &owner, false),
            "InvalidSignature",
        ),
        // The funder pays the priority fee, so an outsized price is refused.
        (overpriced_creation_tx(funder, &owner), "InvalidTransaction"),
        // Nor can a v1 message hide one in its config.
        (v1_creation_tx(funder, &owner), "InvalidTransaction"),
        // A lighthouse assertion is fine, anything outside that range is not.
        (
            lighthouse_memory_creation_tx(funder, &owner),
            "InvalidTransaction",
        ),
    ] {
        let (status, kind) = post_order(addr, transaction).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected)
        );
    }

    // Intent-level rejections: the funder as owner, equal mints, and a
    // validTo outside the validity bounds.
    let mut funder_owned = sponsored_intent(owner.pubkey(), false);
    funder_owned.owner = funder;
    let mut same_token = sponsored_intent(owner.pubkey(), false);
    same_token.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint: same_token.sell.mint,
            token_account: same_token.buy.encode().1,
        },
    );
    let mut expiring = sponsored_intent(owner.pubkey(), false);
    expiring.valid_to = u32::try_from(chrono::Utc::now().timestamp() + 30).unwrap();
    let mut distant = sponsored_intent(owner.pubkey(), false);
    distant.valid_to =
        u32::try_from(chrono::Utc::now().timestamp() + 2 * 365 * 24 * 60 * 60).unwrap();
    for (intent, expected) in [
        (funder_owned, "InvalidTransaction"),
        (same_token, "SameBuyAndSellToken"),
        (expiring, "InsufficientValidTo"),
        (distant, "ExcessiveValidTo"),
    ] {
        let transaction = creation_tx(funder, &owner, &intent, vec![], true);
        let (status, kind) = post_order(addr, transaction).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected)
        );
    }

    // A zero sell amount, which only the encoded bytes can carry.
    let intent = sponsored_intent(owner.pubkey(), false);
    let mut create = create_order(funder, owner.pubkey(), &intent);
    let sell_amount = create.data.len()
        - cow_settlement_interface::data::intent::EncodedOrderIntent::SIZE
        + cow_settlement_interface::data::intent::fixtures::SELL_AMOUNT_OFFSET;
    create.data[sell_amount..sell_amount + size_of::<u64>()].fill(0);
    let transaction = signed_creation_tx(funder, &owner, vec![create], true);
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "ZeroAmount")
    );

    // wSOL sold for native SOL.
    let mut unwrap = native_buy_intent(owner.pubkey(), 1_000_000_000);
    unwrap.sell.mint = spl_token_interface::native_mint::ID;
    let (status, kind) = post_order(addr, creation_tx(funder, &owner, &unwrap, vec![], true)).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "SameBuyAndSellToken")
    );

    // A well-formed transaction whose blockhash already died.
    let addr = spawn_placing_server(
        PgPool::connect_lazy("postgresql://").unwrap(),
        funder,
        false,
        &sponsored_intent(owner.pubkey(), false),
    )
    .await;
    let (status, kind) = post_order(addr, sponsored_creation_tx(funder, &owner, true)).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "BlockhashExpired")
    );
}

/// A client's v1 creation in the wire format fails the version check.
#[tokio::test]
async fn create_order_refuses_a_v1_creation_for_its_version() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({ "partiallySignedTx": v1_creation_tx(funder, &owner) }))
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json["description"],
        "a creation transaction must be legacy or v0"
    );
}

/// A placement's app data must agree with the intent, which signed the hash:
/// a document hashing to it passes on to the account checks, with or without
/// its hash alongside, and so does the zero hash, which names the empty
/// document, named or implied by no app data at all. A document or hash that
/// disagrees is refused, as is a hash as the document, a hash without its
/// document, and a document that is not a JSON object.
#[tokio::test]
async fn create_order_checks_the_app_data() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let document = r#"{"appCode":"test"}"#;
    let hash = app_data::hash_full_app_data(document.as_bytes());
    let hash_hex = const_hex::encode_prefixed(hash);
    let other_hex = format!("0x{}", "11".repeat(32));
    let zero_hex = format!("0x{}", "00".repeat(32));
    let mut intent = sponsored_intent(owner.pubkey(), false);
    intent.app_data = hash;
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let mut zero_intent = sponsored_intent(owner.pubkey(), false);
    zero_intent.app_data = [0; 32];
    let zero_transaction = creation_tx(funder, &owner, &zero_intent, vec![], true);
    let body = |transaction: &str, app_data: Option<&str>, app_data_hash: Option<&str>| {
        let mut body = serde_json::json!({ "partiallySignedTx": transaction });
        if let Some(app_data) = app_data {
            body["appData"] = serde_json::json!(app_data);
        }
        if let Some(app_data_hash) = app_data_hash {
            body["appDataHash"] = serde_json::json!(app_data_hash);
        }
        body
    };

    // Refusals answer before any chain probe.
    let addr = spawn_sponsored_server(
        PgPool::connect_lazy("postgresql://").unwrap(),
        funder,
        false,
    )
    .await;
    for (app_data, app_data_hash, expected) in [
        (Some(r#"{"appCode":"other"}"#), None, "AppDataHashMismatch"),
        (
            Some(document),
            Some(other_hex.as_str()),
            "AppDataHashMismatch",
        ),
        (Some(other_hex.as_str()), None, "AppDataHashMismatch"),
        (
            Some(hash_hex.as_str()),
            Some(hash_hex.as_str()),
            "InvalidAppData",
        ),
        (None, Some(hash_hex.as_str()), "InvalidRequestBody"),
        (Some("[]"), None, "InvalidAppData"),
    ] {
        let (status, kind) =
            post_order_body(addr, body(&transaction, app_data, app_data_hash)).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected),
            "{app_data:?} {app_data_hash:?}"
        );
    }

    // The mock answers each probe once, so every passing placement gets a
    // fresh server.
    for (transaction, app_data, app_data_hash) in [
        (&transaction, Some(document), None),
        (&transaction, Some(document), Some(hash_hex.as_str())),
        (&zero_transaction, None, None),
        (&zero_transaction, Some(zero_hex.as_str()), None),
    ] {
        let addr = spawn_placing_server(
            PgPool::connect_lazy("postgresql://").unwrap(),
            funder,
            false,
            &intent,
        )
        .await;
        let (status, kind) =
            post_order_body(addr, body(transaction, app_data, app_data_hash)).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, PASSED_ACCOUNT_CHECKS),
            "{app_data:?} {app_data_hash:?}"
        );
    }
}

/// A native SOL buy pays a wallet the System Program owns and leaves it
/// rent-exempt: an account of another program is rejected, and so is a payout
/// that can leave the wallet under the minimum. A passing order moves on to
/// the blockhash check. The lookup answers the sell mint, nothing for the
/// Clock sysvar, the wallet, then the owner's sell token account.
#[tokio::test]
async fn create_order_checks_the_native_buy_wallet() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let floor = solana_sdk::rent::Rent::default().minimum_balance(0);
    let system = solana_system_interface::program::ID;
    let wallet = |lamports, owner| {
        Some(solana_sdk::account::Account {
            lamports,
            owner,
            ..Default::default()
        })
    };
    let buy = |buy_amount| native_buy_intent(owner.pubkey(), buy_amount);
    let partial = |buy_amount| {
        let mut intent = buy(buy_amount);
        intent.flags.partially_fillable = true;
        intent
    };
    for (index, (account, intent, expected)) in [
        (
            wallet(2_039_280, spl_token_interface::ID),
            buy(1_000_000_000),
            "InvalidNativeBuy",
        ),
        (
            wallet(2_039_280, system),
            buy(1_000_000_000),
            PASSED_ACCOUNT_CHECKS,
        ),
        (None, buy(floor - 1), "InvalidNativeBuy"),
        (None, partial(1_000_000_000), "InvalidNativeBuy"),
        (
            wallet(1_000, system),
            buy(floor - 1_000),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            wallet(1_000, system),
            buy(floor - 1_001),
            "InvalidNativeBuy",
        ),
        (wallet(floor, system), partial(1), PASSED_ACCOUNT_CHECKS),
    ]
    .into_iter()
    .enumerate()
    {
        let lookup = with_sell_account(
            accounts_response(&[Some(mint_account(spl_token_interface::ID)), None, account]),
            &intent,
        );
        let addr = spawn_sponsored_server_with(
            PgPool::connect_lazy("postgresql://").unwrap(),
            funder,
            sponsored_mocks(false, lookup),
        )
        .await;
        let transaction = creation_tx(funder, &owner, &intent, vec![], true);
        let (status, kind) = post_order(addr, transaction).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected),
            "case {index}"
        );
    }
}

/// The buy token account must be one the settlement can pay out to as is,
/// or the owner's associated token account under the buy mint's token
/// program, which the settlement creates when missing. A custom receiver's
/// missing account cannot be placed. A passing order moves on to the
/// blockhash check. The lookup answers the sell and buy mints, the Clock
/// sysvar, the buy token account, then the owner's sell token account.
#[tokio::test]
async fn create_order_checks_the_buy_token_account() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let receiver = solana_sdk::pubkey::Pubkey::new_unique();

    let paid_to_owner = sponsored_intent(owner.pubkey(), false);
    let mint = buy_mint(&paid_to_owner);
    let mut paid_to_receiver = sponsored_intent(owner.pubkey(), false);
    paid_to_receiver.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint,
            token_account: ata(receiver, mint),
        },
    );

    let receiver_token_account = solana_testlib::token_account_json(&mint, &receiver);
    let lamports_only = solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: solana_sdk::rent::Rent::default().minimum_balance(0),
        owner: solana_system_interface::program::ID,
        ..Default::default()
    });
    let lookup = |token_program, buy_account: Option<serde_json::Value>| {
        let mint = solana_testlib::account_json(&mint_account(token_program));
        with_sell_account(
            solana_testlib::multiple_accounts_json([
                mint.clone(),
                mint,
                serde_json::Value::Null,
                buy_account.unwrap_or(serde_json::Value::Null),
            ]),
            &paid_to_owner,
        )
    };
    let spl_token = spl_token_interface::ID;
    let token_2022 = spl_token_2022_interface::ID;

    for (name, intent, accounts, expected) in [
        (
            "owner's missing ATA: the settlement creates it",
            &paid_to_owner,
            lookup(spl_token, None),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            "owner's ATA holding only lamports: the idempotent create allocates over it",
            &paid_to_owner,
            lookup(spl_token, Some(lamports_only)),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            "owner's SPL Token ATA on a Token-2022 mint: the settlement would create the \
             Token-2022 one",
            &paid_to_owner,
            lookup(token_2022, None),
            "InvalidTransaction",
        ),
        (
            "receiver's missing ATA: nothing can derive whose wallet to create it for",
            &paid_to_receiver,
            lookup(spl_token, None),
            "InvalidTransaction",
        ),
        (
            "receiver's existing token account",
            &paid_to_receiver,
            lookup(spl_token, Some(receiver_token_account)),
            PASSED_ACCOUNT_CHECKS,
        ),
    ] {
        let addr = spawn_sponsored_server_with(
            PgPool::connect_lazy("postgresql://").unwrap(),
            funder,
            sponsored_mocks(false, accounts),
        )
        .await;
        let transaction = creation_tx(funder, &owner, intent, vec![], true);
        let (status, kind) = post_order(addr, transaction).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected),
            "{name}"
        );
    }
}

/// The sell token account must be the owner's unfrozen account of the sell
/// mint. A missing one, or a system account holding only lamports, passes
/// only when the bundle creates it. Unless the bundle approves it, the account
/// must allow the settlement state PDA the sell amount. It must hold the sell
/// amount, counting the SOL the wrap syncs into it. The lookup answers the
/// sell and buy mints, the Clock sysvar, the buy token account, then the sell
/// token account.
#[tokio::test]
async fn create_order_checks_the_sell_token_account() {
    const MISSING: serde_json::Value = serde_json::Value::Null;
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let stranger = solana_sdk::pubkey::Pubkey::new_unique();
    let receiver = solana_sdk::pubkey::Pubkey::new_unique();
    let wsol = spl_token_interface::native_mint::ID;

    let wrapped = sponsored_intent(owner.pubkey(), true);
    let preparations = full_preparations(owner.pubkey(), &wrapped);
    let wrap = creation_tx(funder, &owner, &wrapped, preparations.clone(), true);
    let wrap_without_create =
        creation_tx(funder, &owner, &wrapped, preparations[1..].to_vec(), true);
    let wrap_without_approve =
        creation_tx(funder, &owner, &wrapped, preparations[..3].to_vec(), true);
    let mut unsynced = preparations.clone();
    unsynced.remove(2);
    let wrap_without_sync = creation_tx(funder, &owner, &wrapped, unsynced, true);
    let token = sponsored_intent(owner.pubkey(), false);
    let sell = creation_tx(funder, &owner, &token, vec![], true);
    let mint = buy_mint(&token);
    let mut received = sponsored_intent(owner.pubkey(), false);
    received.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint,
            token_account: ata(receiver, mint),
        },
    );
    let pay_receiver = creation_tx(funder, &owner, &received, vec![], true);

    let account = solana_testlib::token_account_json;
    let lamports_only = solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 1_000_000,
        owner: solana_system_interface::program::ID,
        ..Default::default()
    });
    let mut frozen = vec![0; spl_token_interface::state::Account::LEN];
    spl_token_interface::state::Account {
        mint: token.sell.mint,
        owner: owner.pubkey(),
        state: spl_token_interface::state::AccountState::Frozen,
        ..Default::default()
    }
    .pack_into_slice(&mut frozen);
    let frozen = solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 2_039_280,
        owner: spl_token_interface::ID,
        data: frozen,
        ..Default::default()
    });
    let lookup = |buy_account: serde_json::Value, sell_account: serde_json::Value| {
        let mint = solana_testlib::account_json(&mint_account(spl_token_interface::ID));
        solana_testlib::multiple_accounts_json([
            mint.clone(),
            mint,
            serde_json::Value::Null,
            buy_account,
            sell_account,
        ])
    };

    for (name, transaction, receiver, accounts, expected) in [
        (
            "wSOL account handed to another owner",
            &wrap,
            None,
            lookup(MISSING, account(&wsol, &stranger)),
            "InvalidSellTokenAccount",
        ),
        (
            "missing wSOL account: the wrap creates it",
            &wrap,
            None,
            lookup(MISSING, MISSING),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            "wSOL address holding only lamports: the wrap allocates over it",
            &wrap,
            None,
            lookup(MISSING, lamports_only),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            "the owner's wSOL account",
            &wrap,
            None,
            lookup(MISSING, account(&wsol, &owner.pubkey())),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            "missing wSOL account the wrap does not create",
            &wrap_without_create,
            None,
            lookup(MISSING, MISSING),
            "InvalidSellTokenAccount",
        ),
        (
            "missing wSOL account the wrap creates without approving it",
            &wrap_without_approve,
            None,
            lookup(MISSING, MISSING),
            "InsufficientAllowance",
        ),
        (
            "missing wSOL account the wrap funds without syncing it",
            &wrap_without_sync,
            None,
            lookup(MISSING, MISSING),
            "InsufficientBalance",
        ),
        (
            "token account of another owner",
            &sell,
            None,
            lookup(MISSING, account(&token.sell.mint, &stranger)),
            "InvalidSellTokenAccount",
        ),
        (
            "the owner's token account of another mint",
            &sell,
            None,
            lookup(MISSING, account(&mint, &owner.pubkey())),
            "InvalidSellTokenAccount",
        ),
        (
            "the owner's frozen token account",
            &sell,
            None,
            lookup(MISSING, frozen),
            "InvalidSellTokenAccount",
        ),
        (
            "missing token account the bundle does not create",
            &sell,
            None,
            lookup(MISSING, MISSING),
            "InvalidSellTokenAccount",
        ),
        (
            "the owner's token account allowing less than the sell amount",
            &sell,
            None,
            lookup(
                MISSING,
                sell_account_json(&token.sell.mint, &owner.pubkey(), 1_000, 999),
            ),
            "InsufficientAllowance",
        ),
        (
            "the owner's token account holding less than the sell amount",
            &sell,
            None,
            lookup(
                MISSING,
                sell_account_json(&token.sell.mint, &owner.pubkey(), 999, 1_000),
            ),
            "InsufficientBalance",
        ),
        (
            "the owner's token account",
            &sell,
            None,
            lookup(
                MISSING,
                sell_account_json(&token.sell.mint, &owner.pubkey(), 1_000, 1_000),
            ),
            PASSED_ACCOUNT_CHECKS,
        ),
        (
            "paying a custom receiver from the owner's token account",
            &pay_receiver,
            Some(receiver.to_string()),
            lookup(
                account(&mint, &receiver),
                sell_account_json(&token.sell.mint, &owner.pubkey(), 1_000, 1_000),
            ),
            PASSED_ACCOUNT_CHECKS,
        ),
    ] {
        let addr = spawn_sponsored_server_with(
            PgPool::connect_lazy("postgresql://").unwrap(),
            funder,
            sponsored_mocks(false, accounts),
        )
        .await;
        let (status, kind) = post_order_body(
            addr,
            serde_json::json!({ "partiallySignedTx": transaction, "receiver": receiver }),
        )
        .await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected),
            "{name}"
        );
    }
}

/// A bundle that creates the buy token account is rejected, whoever pays
/// for it, whichever token program it uses, whoever
/// owns the account, and wherever it sits in the template. Validation
/// rejects it, so no RPC probe is consumed.
#[tokio::test]
async fn create_order_rejects_creating_the_buy_token_account() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let receiver = solana_sdk::pubkey::Pubkey::new_unique();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let owned = sponsored_intent(owner.pubkey(), false);
    let mint = buy_mint(&owned);
    let with_buy_account = |token_account| {
        let mut intent = sponsored_intent(owner.pubkey(), false);
        intent.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
            cow_settlement_interface::data::intent::TokenAsset {
                mint,
                token_account,
            },
        );
        intent
    };
    let received = with_buy_account(ata(receiver, mint));
    let token_2022 = with_buy_account(
        spl_associated_token_account_interface::address::get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint,
            &spl_token_2022_interface::ID,
        ),
    );
    let approve = spl_token_interface::instruction::approve(
        &spl_token_interface::ID,
        &owned.sell.token_account,
        &state_pda(),
        &owner.pubkey(),
        &[],
        owned.sell_amount.get(),
    )
    .unwrap();

    for (index, (intent, preparations)) in [
        // Paid by the funder.
        (&owned, vec![destination_creation(funder, owner.pubkey(), &owned)]),
        // Paid by the owner.
        (
            &owned,
            vec![
                spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                    &owner.pubkey(),
                    &owner.pubkey(),
                    &mint,
                    &spl_token_interface::ID,
                ),
            ],
        ),
        // Under Token-2022.
        (
            &token_2022,
            vec![
                spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                    &funder,
                    &owner.pubkey(),
                    &mint,
                    &spl_token_2022_interface::ID,
                ),
            ],
        ),
        // For a custom receiver.
        (&received, vec![destination_creation(funder, receiver, &received)]),
        // After a valid delegation.
        (
            &owned,
            vec![
                approve,
                destination_creation(funder, owner.pubkey(), &owned),
            ],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let transaction = creation_tx(funder, &owner, intent, preparations, true);
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/api/v1/orders"))
            .json(&serde_json::json!({ "partiallySignedTx": transaction }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let json: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            (
                status,
                json["errorType"].as_str(),
                json["description"].as_str()
            ),
            (
                reqwest::StatusCode::BAD_REQUEST,
                Some("InvalidTransaction"),
                Some("the bundle must not create the buy token account"),
            ),
            "case {index}"
        );
    }
}

/// A creation whose two required signers leave the owner outside the signer
/// region is rejected: on chain the creation would demand the owner's
/// signature, so accepting it would only defer the failure past a won auction.
#[tokio::test]
async fn create_order_requires_the_owner_as_signer() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let stranger = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let intent = sponsored_intent(owner.pubkey(), false);
    let mut create = create_order(funder, owner.pubkey(), &intent);
    // Demote the owner out of the signer region.
    for account in &mut create.accounts {
        account.is_signer &= account.pubkey != owner.pubkey();
    }
    let message = solana_sdk::message::Message::new_with_blockhash(
        &[
            solana_system_interface::instruction::transfer(
                &stranger.pubkey(),
                &stranger.pubkey(),
                1,
            ),
            create,
        ],
        Some(&funder),
        &solana_sdk::hash::Hash::new_unique(),
    );
    assert_eq!(message.header.num_required_signatures, 2);
    let serialized = message.serialize();
    let signatures = message.account_keys[..2]
        .iter()
        .map(|key| {
            if *key == stranger.pubkey() {
                stranger.sign_message(&serialized)
            } else {
                solana_sdk::signature::Signature::default()
            }
        })
        .collect();
    let tx = solana_sdk::transaction::VersionedTransaction {
        signatures,
        message: solana_sdk::message::VersionedMessage::Legacy(message),
    };
    let transaction = base64::prelude::BASE64_STANDARD.encode(wincode::serialize(&tx).unwrap());
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidSignature")
    );
}

/// The funder pays the base fee of every required signature, so a creation
/// padded with a third signer is rejected even when every signer signed.
#[tokio::test]
async fn create_order_rejects_an_extra_required_signer() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let extra = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let intent = sponsored_intent(owner.pubkey(), false);
    // Compute-budget instructions sit outside the template, so the extra
    // signer rides on one without breaking it.
    let mut padding =
        solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(200_000);
    padding
        .accounts
        .push(solana_sdk::instruction::AccountMeta::new_readonly(
            extra.pubkey(),
            true,
        ));
    let message = solana_sdk::message::Message::new_with_blockhash(
        &[create_order(funder, owner.pubkey(), &intent), padding],
        Some(&funder),
        &solana_sdk::hash::Hash::new_unique(),
    );
    assert_eq!(message.header.num_required_signatures, 3);
    let serialized = message.serialize();
    let signatures = message.account_keys[..3]
        .iter()
        .map(|key| {
            [&owner, &extra]
                .into_iter()
                .find(|signer| signer.pubkey() == *key)
                .map(|signer| signer.sign_message(&serialized))
                .unwrap_or_default()
        })
        .collect();
    let tx = solana_sdk::transaction::VersionedTransaction {
        signatures,
        message: solana_sdk::message::VersionedMessage::Legacy(message),
    };
    let transaction = base64::prelude::BASE64_STANDARD.encode(wincode::serialize(&tx).unwrap());
    let (status, json) = post_order_response(
        addr,
        serde_json::json!({ "partiallySignedTx": transaction }),
    )
    .await;
    assert_eq!(
        (
            status,
            json["errorType"].as_str(),
            json["description"].as_str()
        ),
        (
            reqwest::StatusCode::BAD_REQUEST,
            Some("InvalidTransaction"),
            Some(
                "a creation transaction must have exactly two required signers: the funder and \
                 the owner"
            )
        )
    );
}

#[tokio::test]
async fn create_order_requires_exactly_two_signature_slots() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    for slots in [1, 3] {
        let transaction = sponsored_creation_tx(funder, &owner, true);
        let bytes = base64::prelude::BASE64_STANDARD
            .decode(transaction)
            .unwrap();
        let mut tx: solana_sdk::transaction::VersionedTransaction =
            wincode::deserialize(&bytes).unwrap();
        assert_eq!(tx.message.header().num_required_signatures, 2);
        tx.signatures
            .resize(slots, solana_sdk::signature::Signature::default());
        let transaction = base64::prelude::BASE64_STANDARD.encode(wincode::serialize(&tx).unwrap());
        let (status, json) = post_order_response(
            addr,
            serde_json::json!({ "partiallySignedTx": transaction }),
        )
        .await;
        assert_eq!(
            (
                status,
                json["errorType"].as_str(),
                json["description"].as_str()
            ),
            (
                reqwest::StatusCode::BAD_REQUEST,
                Some("InvalidTransaction"),
                Some(
                    "a creation transaction must have exactly one signature slot per required \
                     signer"
                )
            )
        );
    }
}

#[tokio::test]
async fn create_order_requires_the_instruction_owner_to_match_the_intent() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let intent = sponsored_intent(owner.pubkey(), false);
    let mut create = create_order(funder, owner.pubkey(), &intent);
    create.accounts[0] = solana_sdk::instruction::AccountMeta::new_readonly(
        solana_sdk::pubkey::Pubkey::new_unique(),
        false,
    );
    let mut padding =
        solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(200_000);
    padding
        .accounts
        .push(solana_sdk::instruction::AccountMeta::new_readonly(
            owner.pubkey(),
            true,
        ));
    let transaction = signed_creation_tx(funder, &owner, vec![create, padding], true);
    let (status, json) = post_order_response(
        addr,
        serde_json::json!({ "partiallySignedTx": transaction }),
    )
    .await;
    assert_eq!(
        (
            status,
            json["errorType"].as_str(),
            json["description"].as_str()
        ),
        (
            reqwest::StatusCode::BAD_REQUEST,
            Some("InvalidTransaction"),
            Some("the instruction owner must match the order owner")
        )
    );
}

#[tokio::test]
async fn create_order_rejects_unsanitized_messages() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let intent = sponsored_intent(owner.pubkey(), false);
    let transaction = || {
        let encoded = signed_creation_tx(
            funder,
            &owner,
            vec![
                create_order(funder, owner.pubkey(), &intent),
                solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                    200_000,
                ),
            ],
            true,
        );
        let bytes = base64::prelude::BASE64_STANDARD.decode(encoded).unwrap();
        let transaction: solana_sdk::transaction::VersionedTransaction =
            wincode::deserialize(&bytes).unwrap();
        transaction
    };
    let resign = |transaction: &mut solana_sdk::transaction::VersionedTransaction| {
        let serialized = transaction.message.serialize();
        for (index, key) in transaction
            .message
            .static_account_keys()
            .iter()
            .take(2)
            .enumerate()
        {
            if *key == owner.pubkey() {
                transaction.signatures[index] = owner.sign_message(&serialized);
            }
        }
    };

    let mut duplicate = transaction();
    let solana_sdk::message::VersionedMessage::Legacy(message) = &mut duplicate.message else {
        unreachable!()
    };
    message.account_keys.push(funder);
    resign(&mut duplicate);

    let mut readonly_payer = transaction();
    let solana_sdk::message::VersionedMessage::Legacy(message) = &mut readonly_payer.message else {
        unreachable!()
    };
    message.header.num_readonly_signed_accounts = 2;
    resign(&mut readonly_payer);

    let mut out_of_bounds = transaction();
    let solana_sdk::message::VersionedMessage::Legacy(message) = &mut out_of_bounds.message else {
        unreachable!()
    };
    let compute_budget = message
        .instructions
        .iter()
        .position(|instruction| {
            message.account_keys[usize::from(instruction.program_id_index)]
                == solana_compute_budget_interface::ID
        })
        .unwrap();
    message.instructions[compute_budget].accounts.push(u8::MAX);
    resign(&mut out_of_bounds);

    for (transaction, description) in [
        (
            duplicate,
            "a creation transaction must not contain duplicate account keys",
        ),
        (readonly_payer, "the transaction is malformed"),
        (out_of_bounds, "the transaction is malformed"),
    ] {
        let transaction =
            base64::prelude::BASE64_STANDARD.encode(wincode::serialize(&transaction).unwrap());
        let (status, json) = post_order_response(
            addr,
            serde_json::json!({ "partiallySignedTx": transaction }),
        )
        .await;
        assert_eq!(
            (
                status,
                json["errorType"].as_str(),
                json["description"].as_str()
            ),
            (
                reqwest::StatusCode::BAD_REQUEST,
                Some("InvalidTransaction"),
                Some(description)
            )
        );
    }
}

/// Preparation instructions outside the template, touching the funder, out of
/// order, or approving less than the sell amount are rejected. All rejections
/// come from validation, so no database or RPC probe is consumed.
#[tokio::test]
async fn create_order_checks_the_preparation_template() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner_keypair = solana_sdk::signer::keypair::Keypair::new();
    let owner = owner_keypair.pubkey();
    let intent = sponsored_intent(owner, true);
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;

    let transfer = |from: solana_sdk::pubkey::Pubkey| {
        solana_system_interface::instruction::transfer(&from, &intent.sell.token_account, 1_000)
    };
    let approve = |delegate: solana_sdk::pubkey::Pubkey, amount: u64| {
        spl_token_interface::instruction::approve(
            &spl_token_interface::ID,
            &intent.sell.token_account,
            &delegate,
            &owner,
            &[],
            amount,
        )
        .unwrap()
    };

    for (preparations, expected) in [
        // A program outside the template never rides on the funder's fee.
        (
            vec![solana_sdk::instruction::Instruction::new_with_bytes(
                solana_sdk::pubkey::Pubkey::new_unique(),
                &[],
                vec![],
            )],
            "InvalidTransaction",
        ),
        // A transfer draining the funder instead of wrapping the owner's SOL.
        (vec![transfer(funder)], "InvalidTransaction"),
        // A delegation to anyone but the settlement state PDA.
        (
            vec![approve(solana_sdk::pubkey::Pubkey::new_unique(), 1_000)],
            "WrongDelegate",
        ),
        // A delegation below the sell amount.
        (vec![approve(state_pda(), 999)], "InsufficientAllowance"),
        // A plain creation, which reverts once anyone creates the account.
        (
            vec![
                spl_associated_token_account_interface::instruction::create_associated_token_account(
                    &owner,
                    &owner,
                    &intent.sell.mint,
                    &spl_token_interface::ID,
                ),
            ],
            "InvalidTransaction",
        ),
        // An account creation for a mint the order does not trade.
        (
            vec![
                spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                    &funder,
                    &owner,
                    &solana_sdk::pubkey::Pubkey::new_unique(),
                    &spl_token_interface::ID,
                ),
            ],
            "InvalidTransaction",
        ),
        // Steps out of template order.
        (
            vec![approve(state_pda(), 1_000), transfer(owner)],
            "InvalidTransaction",
        ),
        // A step twice.
        (
            vec![approve(state_pda(), 1_000), approve(state_pda(), 1_000)],
            "InvalidTransaction",
        ),
    ] {
        let transaction = creation_tx(funder, &owner_keypair, &intent, preparations, true);
        let (status, kind) = post_order(addr, transaction).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected)
        );
    }

    // Wrap steps on an order that does not sell native SOL.
    let plain = sponsored_intent(owner, false);
    let wrap =
        solana_system_interface::instruction::transfer(&owner, &plain.sell.token_account, 1_000);
    let transaction = creation_tx(funder, &owner_keypair, &plain, vec![wrap], true);
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidTransaction")
    );

    // A native SOL buy has no buy token account to create, not even a wSOL
    // one.
    let native = native_buy_intent(owner, 1_000_000_000);
    let creation =
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &funder,
            &owner,
            &spl_token_interface::native_mint::ID,
            &spl_token_interface::ID,
        );
    let transaction = creation_tx(funder, &owner_keypair, &native, vec![creation], true);
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidTransaction")
    );

    // A wrapped sell account owned by a stranger is rejected even when the
    // intent names it.
    let stranger = solana_sdk::pubkey::Pubkey::new_unique();
    let mut foreign_sell = sponsored_intent(owner, true);
    foreign_sell.sell.token_account = ata(stranger, foreign_sell.sell.mint);
    let preparations = vec![
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &funder,
            &stranger,
            &foreign_sell.sell.mint,
            &spl_token_interface::ID,
        ),
    ];
    let transaction = creation_tx(funder, &owner_keypair, &foreign_sell, preparations, true);
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidTransaction")
    );

    // The associated token program creates an account only at its derived
    // address, so a wSOL account the intent names elsewhere is rejected.
    let mut misplaced = sponsored_intent(owner, true);
    misplaced.sell.token_account = solana_sdk::pubkey::Pubkey::new_unique();
    let mut creation =
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &owner,
            &owner,
            &misplaced.sell.mint,
            &spl_token_interface::ID,
        );
    creation.accounts[1].pubkey = misplaced.sell.token_account;
    let transaction = creation_tx(funder, &owner_keypair, &misplaced, vec![creation], true);
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidTransaction")
    );
}

/// A native SOL sell whose wSOL account creation the funder pays is refused:
/// nothing charges the rent back, and the owner closes the account after the
/// fill and keeps it.
#[tokio::test]
async fn create_order_rejects_a_funder_paid_sell_account_creation() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr =
        spawn_sponsored_server(PgPool::connect_lazy("postgresql://").unwrap(), funder, true).await;
    let intent = sponsored_intent(owner.pubkey(), true);
    let mut preparations = full_preparations(owner.pubkey(), &intent);
    preparations[0] = spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
        &funder,
        &owner.pubkey(),
        &intent.sell.mint,
        &spl_token_interface::ID,
    );
    let transaction = creation_tx(funder, &owner, &intent, preparations, true);
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidTransaction")
    );
}

/// Placement reads the order's mints: one the settlement program cannot move
/// answers `UnsupportedToken`, and a delegation through a token program other
/// than the mint's owner is an invalid transaction. Every case gets a fresh
/// server, since the mock answers the mint lookup once.
#[tokio::test]
async fn create_order_checks_the_mints_on_chain() {
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let intent = sponsored_intent(owner.pubkey(), false);
    let classic = Some(mint_account(spl_token_interface::ID));
    // No preparation steps.
    let plain = sponsored_creation_tx(funder, &owner, true);
    let token_2022_approve = creation_tx(
        funder,
        &owner,
        &intent,
        vec![
            spl_token_2022_interface::instruction::approve(
                &spl_token_2022_interface::ID,
                &intent.sell.token_account,
                &state_pda(),
                &owner.pubkey(),
                &[],
                1_000,
            )
            .unwrap(),
        ],
        true,
    );

    for (transaction, mints, expected) in [
        // The sell mint does not exist.
        (plain, [None, classic.clone()], "UnsupportedToken"),
        // The sell mint lives under SPL Token but its delegation goes
        // through Token-2022.
        (
            token_2022_approve,
            [classic.clone(), classic],
            "InvalidTransaction",
        ),
    ] {
        let [sell, buy] = mints;
        let lookup = with_sell_account(accounts_response(&[sell, buy, None, None]), &intent);
        let addr = spawn_sponsored_server_with(
            PgPool::connect_lazy("postgresql://").unwrap(),
            funder,
            sponsored_mocks(true, lookup),
        )
        .await;
        let (status, kind) = post_order(addr, transaction).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, expected)
        );
    }
}

/// The happy path lands the order and the duplicate is rejected.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_persists_a_sponsored_order() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    // The full preparation prefix in front of `CreateOrder`, as the frontend
    // sends it for a first-time native-SOL sell.
    let intent = sponsored_intent(owner.pubkey(), true);
    // Wrapped the way Phantom sends it: compute budget and Lighthouse
    // assertions before our instructions, and another assertion after.
    let mut preparations = vec![
        solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_price(10_000),
        // Discriminator 6 is `AssertAccountInfoMulti`.
        lighthouse(6, owner.pubkey()),
        lighthouse(6, funder),
    ];
    preparations.extend(full_preparations(owner.pubkey(), &intent));
    let transaction = creation_tx_wrapped(
        funder,
        &owner,
        &intent,
        preparations,
        vec![
            solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                12_769,
            ),
            // Discriminator 10 is `AssertTokenAccountMulti`.
            lighthouse(10, owner.pubkey()),
        ],
        true,
    );
    let quote_id = db::save_quote(
        &pool,
        &db::Quote {
            sell_token: ByteArray(intent.sell.mint.to_bytes()),
            buy_token: ByteArray(intent.buy.encode().0.to_bytes()),
            sell_amount: intent.sell_amount.get(),
            buy_amount: intent.buy_amount.get(),
            network_fee: 0,
            sell_token_price: 1_000_000_000,
            buy_token_price: 1_000_000_000,
            kind: OrderKind::Sell,
            solver: ByteArray([0xDD; 32]),
            verified: false,
            expiration: chrono::Utc::now() + chrono::Duration::seconds(60),
        },
    )
    .await
    .unwrap();

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({ "partiallySignedTx": transaction.clone(), "quoteId": quote_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let uid: String = response.json().await.unwrap();
    assert!(uid.starts_with("0x") && uid.len() == 66);

    let (stored, expiry): (Vec<u8>, i64) =
        sqlx::query_as("SELECT presigned_transaction, last_valid_block_height FROM solana.orders")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!stored.is_empty());
    // Mocked height 100 plus the maximum blockhash age.
    assert_eq!(expiry, 250);
    let linked: (Vec<u8>, Option<i64>, String) =
        sqlx::query_as("SELECT order_uid, quote_id, sell_amount::text FROM solana.order_quotes")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(linked.0, const_hex::decode(&uid[2..]).unwrap());
    assert_eq!(linked.1, Some(quote_id));
    assert_eq!(linked.2, intent.sell_amount.to_string());

    // The duplicate check runs after the RPC probes and the mock answers
    // each probe once, so the duplicate goes through a fresh server over the
    // same database.
    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    let (status, kind) = post_order(addr, transaction).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "DuplicatedOrder")
    );

    // A named quote that does not match the order (wrong pair here) is
    // dropped and the dead quoter has no route: the order lands unlinked.
    let other_owner = solana_sdk::signer::keypair::Keypair::new();
    let other = sponsored_intent(other_owner.pubkey(), false);
    let addr = spawn_placing_server(pool.clone(), funder, true, &other).await;
    let mismatched = db::save_quote(
        &pool,
        &db::Quote {
            sell_token: ByteArray([0x99; 32]),
            buy_token: ByteArray(other.buy.encode().0.to_bytes()),
            sell_amount: other.sell_amount.get(),
            buy_amount: other.buy_amount.get(),
            network_fee: 0,
            sell_token_price: 1_000_000_000,
            buy_token_price: 1_000_000_000,
            kind: OrderKind::Sell,
            solver: ByteArray([0xDD; 32]),
            verified: false,
            expiration: chrono::Utc::now() + chrono::Duration::seconds(60),
        },
    )
    .await
    .unwrap();
    let transaction = creation_tx(funder, &other_owner, &other, vec![], true);
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({ "partiallySignedTx": transaction, "quoteId": mismatched }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let copies: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.order_quotes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(copies, 1, "the mismatched quote must not be copied");

    // An expired quote is dropped even when everything else matches.
    let late_owner = solana_sdk::signer::keypair::Keypair::new();
    let late = sponsored_intent(late_owner.pubkey(), false);
    let addr = spawn_placing_server(pool.clone(), funder, true, &late).await;
    let expired = db::save_quote(
        &pool,
        &db::Quote {
            sell_token: ByteArray(late.sell.mint.to_bytes()),
            buy_token: ByteArray(late.buy.encode().0.to_bytes()),
            sell_amount: late.sell_amount.get(),
            buy_amount: late.buy_amount.get(),
            network_fee: 0,
            sell_token_price: 1_000_000_000,
            buy_token_price: 1_000_000_000,
            kind: OrderKind::Sell,
            solver: ByteArray([0xDD; 32]),
            verified: false,
            expiration: chrono::Utc::now() - chrono::Duration::seconds(1),
        },
    )
    .await
    .unwrap();
    let transaction = creation_tx(funder, &late_owner, &late, vec![], true);
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({ "partiallySignedTx": transaction, "quoteId": expired }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let copies: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.order_quotes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(copies, 1, "the expired quote must not be copied");
}

/// An order naming no `quoteId` takes the best stored quote with its pair,
/// side and fixed amount: a verified one before any other, then the highest
/// buy amount net of the quote's own network fee, like the EVM search. A
/// quote that is expired, of another amount, of the other side or stored
/// without prices is no match, however good. The copy is the route with the
/// order's cost apart: the quote's network fee and the rent of the order's
/// missing buy token account, each rounded up, a million lamports an atom.
/// An order naming a quote the link drops is quoted afresh instead, like the
/// EVM `find_quote`: with no driver routing it, it lands unlinked, the
/// matching stored quote notwithstanding.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_takes_the_best_stored_quote_when_it_names_none() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let intent = sponsored_intent(owner.pubkey(), false);
    let quote = |sell_amount, buy_amount, kind, seconds| db::Quote {
        sell_token: ByteArray(intent.sell.mint.to_bytes()),
        buy_token: ByteArray(intent.buy.encode().0.to_bytes()),
        sell_amount,
        buy_amount,
        network_fee: 0,
        sell_token_price: 1_000_000_000_000_000,
        buy_token_price: 1_000_000_000_000_000,
        kind,
        solver: ByteArray([0xDD; 32]),
        verified: false,
        expiration: chrono::Utc::now() + chrono::Duration::seconds(seconds),
    };
    db::save_quote(&pool, &quote(1_000, 2_100, OrderKind::Sell, 60))
        .await
        .unwrap();
    // 50.5 atoms of network fee leave 2449, the best of the unverified.
    let best = db::save_quote(
        &pool,
        &db::Quote {
            network_fee: 50_500_000,
            ..quote(1_000, 2_500, OrderKind::Sell, 60)
        },
    )
    .await
    .unwrap();
    // The highest route, 2400 once its 200 atoms of network fee come off.
    db::save_quote(
        &pool,
        &db::Quote {
            network_fee: 200_000_000,
            ..quote(1_000, 2_600, OrderKind::Sell, 60)
        },
    )
    .await
    .unwrap();
    let expired = db::save_quote(&pool, &quote(1_000, 3_000, OrderKind::Sell, -1))
        .await
        .unwrap();
    db::save_quote(&pool, &quote(999, 9_000, OrderKind::Sell, 60))
        .await
        .unwrap();
    db::save_quote(&pool, &quote(1, 2_000, OrderKind::Buy, 60))
        .await
        .unwrap();
    db::save_quote(
        &pool,
        &db::Quote {
            sell_token_price: 0,
            buy_token_price: 0,
            ..quote(1_000, 9_000, OrderKind::Sell, 60)
        },
    )
    .await
    .unwrap();

    // A named quote the link drops is quoted afresh, not swapped for the
    // matching stored one, and the routeless driver leaves the order unlinked.
    let addr = spawn_placing_server(pool.clone(), funder, true, &intent).await;
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({ "partiallySignedTx": transaction, "quoteId": expired }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let copies: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.order_quotes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        copies, 0,
        "a dropped quote id must not fall back to the search"
    );
    // An order naming no quote takes the best stored match.
    let place = || async {
        let owner = solana_sdk::signer::keypair::Keypair::new();
        let intent = sponsored_intent(owner.pubkey(), false);
        let addr = spawn_placing_server(pool.clone(), funder, true, &intent).await;
        let (status, _) =
            post_order(addr, creation_tx(funder, &owner, &intent, vec![], true)).await;
        assert_eq!(status, reqwest::StatusCode::CREATED);
    };
    place().await;
    // A verified quote wins over a better unverified one.
    let verified = db::save_quote(
        &pool,
        &db::Quote {
            verified: true,
            ..quote(1_000, 2_200, OrderKind::Sell, 60)
        },
    )
    .await
    .unwrap();
    place().await;

    let linked: Vec<(Option<i64>, String, String, bool)> = sqlx::query_as(
        "SELECT quote_id, buy_amount::text, execution_cost::text, verified FROM \
         solana.order_quotes ORDER BY creation_timestamp",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        linked,
        vec![
            // 51 atoms of network fee and 3 of rent.
            (Some(best), "2500".to_owned(), "54".to_owned(), false),
            (Some(verified), "2200".to_owned(), "3".to_owned(), true),
        ]
    );
}

/// An order placed on a stored quote pays its own cost on it, in the token
/// the order does not fix: the network fee converts at the buy token's price
/// for a sell order and at the sell token's for a buy order, and an order
/// whose buy token account exists owes no rent, whatever the quote's
/// requester owed. The lookups answer the mints, the Clock sysvar, the buy
/// token account and the owner's sell token account, then the buy token
/// account again for the rent.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_charges_a_stored_quote_the_orders_own_cost() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    // 50.5 million lamports of network fee: 50.5 atoms of the buy token, 25.25
    // of the sell token, rounded up.
    for (kind, intent_kind, cost) in [
        (
            OrderKind::Sell,
            cow_settlement_interface::data::intent::OrderKind::Sell,
            "51",
        ),
        (
            OrderKind::Buy,
            cow_settlement_interface::data::intent::OrderKind::Buy,
            "26",
        ),
    ] {
        let owner = solana_sdk::signer::keypair::Keypair::new();
        let mut intent = sponsored_intent(owner.pubkey(), false);
        intent.flags.kind = intent_kind;
        let buy_mint = intent.buy.encode().0;
        let quote_id = db::save_quote(
            &pool,
            &db::Quote {
                sell_token: ByteArray(intent.sell.mint.to_bytes()),
                buy_token: ByteArray(buy_mint.to_bytes()),
                sell_amount: intent.sell_amount.get(),
                buy_amount: intent.buy_amount.get(),
                network_fee: 50_500_000,
                sell_token_price: 2_000_000_000_000_000,
                buy_token_price: 1_000_000_000_000_000,
                kind,
                solver: ByteArray([0xDD; 32]),
                verified: false,
                expiration: chrono::Utc::now() + chrono::Duration::seconds(60),
            },
        )
        .await
        .unwrap();
        let classic = solana_testlib::account_json(&mint_account(spl_token_interface::ID));
        let buy_account = solana_testlib::token_account_json(&buy_mint, &owner.pubkey());
        let rpc = SolanaRPC::new_mock_with_mocks_map(MocksMap::from_iter([
            (
                RpcRequest::IsBlockhashValid,
                serde_json::json!({
                    "context": { "slot": 1u64, "apiVersion": "2.0.0" },
                    "value": true,
                }),
            ),
            (RpcRequest::GetBlockHeight, serde_json::json!(100u64)),
            (
                RpcRequest::GetMultipleAccounts,
                with_sell_account(
                    solana_testlib::multiple_accounts_json([
                        classic.clone(),
                        classic,
                        serde_json::Value::Null,
                        buy_account.clone(),
                    ]),
                    &intent,
                ),
            ),
            (
                RpcRequest::GetMultipleAccounts,
                solana_testlib::multiple_accounts_json([buy_account]),
            ),
        ]));
        let addr = spawn_sponsored_server_over(pool.clone(), funder, rpc, dead_quoter()).await;

        let response = reqwest::Client::new()
            .post(format!("http://{addr}/api/v1/orders"))
            .json(&serde_json::json!({
                "partiallySignedTx": creation_tx(funder, &owner, &intent, vec![], true),
                "quoteId": quote_id,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CREATED);
        let linked: String = sqlx::query_scalar(
            "SELECT execution_cost::text FROM solana.order_quotes WHERE quote_id = $1",
        )
        .bind(quote_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(linked, cost, "{kind:?}");
    }
}

/// A stored quote without the native prices its cost converts at is not
/// placed on: an order naming it is quoted afresh.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_skips_a_stored_quote_without_prices() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    // Amounts large enough for the fresh quote to absorb the rent.
    let mut intent = sponsored_intent(owner.pubkey(), false);
    intent.sell_amount = std::num::NonZeroU64::new(10_000_000).unwrap();
    intent.buy_amount = std::num::NonZeroU64::new(1_000_000).unwrap();
    let unpriced = db::save_quote(
        &pool,
        &db::Quote {
            sell_token: ByteArray(intent.sell.mint.to_bytes()),
            buy_token: ByteArray(intent.buy.encode().0.to_bytes()),
            sell_amount: 10_000_000,
            buy_amount: 9_000_000,
            network_fee: 0,
            sell_token_price: 0,
            buy_token_price: 0,
            kind: OrderKind::Sell,
            solver: ByteArray([0xDD; 32]),
            verified: false,
            expiration: chrono::Utc::now() + chrono::Duration::seconds(60),
        },
    )
    .await
    .unwrap();
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "5000000",
        "solver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
    }))
    .await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    let addr = spawn_sponsored_quoting_server(
        pool.clone(),
        funder,
        sponsored_mocks(true, classic_lookup(&intent)),
        quoter,
    )
    .await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({
            "partiallySignedTx": creation_tx(funder, &owner, &intent, vec![], true),
            "quoteId": unpriced,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let (quote_id, buy_amount): (Option<i64>, String) =
        sqlx::query_as("SELECT quote_id, buy_amount::text FROM solana.order_quotes")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(quote_id, Some(unpriced));
    assert_eq!(buy_amount, "5000000");
}

/// When no stored quote matches, the drivers quote the order afresh and the
/// order is placed on that quote, stored like one the quote endpoint
/// answers: the route with its network fee apart. The order's copy carries
/// the cost, that fee and the missing buy token account's rent, a lamport an
/// atom at the mocked prices.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_quotes_an_order_no_stored_quote_matches() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": solver.to_string(),
        "networkFee": "6400",
    }))
    .await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let mut intent = sponsored_intent(owner.pubkey(), false);
    intent.sell_amount = std::num::NonZeroU64::new(10_000_000).unwrap();
    intent.buy_amount = std::num::NonZeroU64::new(1_000_000).unwrap();
    let addr = spawn_sponsored_quoting_server(
        pool.clone(),
        funder,
        sponsored_mocks(true, classic_lookup(&intent)),
        quoter,
    )
    .await;

    let (status, _) = post_order(addr, creation_tx(funder, &owner, &intent, vec![], true)).await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    let stored: (i64, String, String, String, OrderKind, Vec<u8>) = sqlx::query_as(
        "SELECT id, sell_amount::text, buy_amount::text, network_fee::text, kind, solver FROM \
         solana.quotes",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            stored.1.as_str(),
            stored.2.as_str(),
            stored.3.as_str(),
            stored.4
        ),
        ("10000000", "3461207", "6400", OrderKind::Sell)
    );
    assert_eq!(stored.5, solver.to_bytes().to_vec());
    let linked: (Option<i64>, String, String, String) = sqlx::query_as(
        "SELECT quote_id, sell_amount::text, buy_amount::text, execution_cost::text FROM \
         solana.order_quotes",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The 6400 network fee and the 2220240 rent.
    assert_eq!(
        linked,
        (
            Some(stored.0),
            "10000000".to_owned(),
            "3461207".to_owned(),
            "2226640".to_owned()
        )
    );
}

/// A fresh quote whose costs swallow the order's amount places the order
/// without a quote: it is out of market, like an order no driver routes.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_places_an_order_its_fresh_quote_cannot_net() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    // The buy amount is under the rent of the missing buy token account.
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "1000",
        "buyAmount": "1000",
        "solver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
    }))
    .await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr = spawn_sponsored_quoting_server(
        pool.clone(),
        funder,
        sponsored_mocks(
            true,
            classic_lookup(&sponsored_intent(owner.pubkey(), false)),
        ),
        quoter,
    )
    .await;

    let (status, _) = post_order(addr, sponsored_creation_tx(funder, &owner, true)).await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let stored: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM solana.orders), (SELECT count(*) FROM solana.quotes), \
         (SELECT count(*) FROM solana.order_quotes)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (1, 0, 0));
}

/// A driver failing for any reason but a missing route rejects the order
/// with the quote's `NoLiquidity`, even when the other driver has no route.
/// The EVM orderbook rejects on an estimator error the same way.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_rejects_an_order_a_driver_failed_to_quote() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let routeless = spawn_routeless_driver().await;
    let quoter = Quoter::new(
        vec![
            format!("http://{routeless}/").parse().unwrap(),
            // Nothing listens here.
            "http://127.0.0.1:1/".parse().unwrap(),
        ],
        Duration::from_secs(1),
    );
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let addr = spawn_sponsored_quoting_server(
        pool.clone(),
        funder,
        sponsored_mocks(
            true,
            classic_lookup(&sponsored_intent(owner.pubkey(), false)),
        ),
        quoter,
    )
    .await;

    let (status, kind) = post_order(addr, sponsored_creation_tx(funder, &owner, true)).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::NOT_FOUND, "NoLiquidity")
    );
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(orders, 0);
}

/// A native SOL buy is placed on a fresh quote paying less than an empty
/// wallet can take: placement checked the payout of the order's own limit,
/// and the quote only tells how far out of market that limit is.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_links_a_native_buy_quoted_under_the_payout_floor() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "1000",
        "buyAmount": "500000",
        "solver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
    }))
    .await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    // The limit is the rent-exempt minimum of an empty wallet.
    let intent = native_buy_intent(owner.pubkey(), 890_880);
    let addr = spawn_sponsored_quoting_server(
        pool.clone(),
        funder,
        sponsored_mocks(
            true,
            with_sell_account(
                accounts_response(&[Some(mint_account(spl_token_interface::ID)), None, None]),
                &intent,
            ),
        ),
        quoter,
    )
    .await;

    let (status, _) = post_order(addr, creation_tx(funder, &owner, &intent, vec![], true)).await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let linked: (String, String) =
        sqlx::query_as("SELECT sell_amount::text, buy_amount::text FROM solana.order_quotes")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(linked, ("1000".to_owned(), "500000".to_owned()));
}

/// The buy account may belong to a wallet other than the owner: the
/// receiver's existing account receives the payout and the order stores it.
/// The lookup answers the sell and buy mints, the Clock sysvar, the
/// receiver's account, then the owner's sell token account.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_accepts_a_custom_receiver() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events \
         CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let receiver = solana_sdk::pubkey::Pubkey::new_unique();
    let mut intent = sponsored_intent(owner.pubkey(), false);
    let buy_mint = intent.buy.encode().0;
    intent.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint: buy_mint,
            token_account: ata(receiver, buy_mint),
        },
    );
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let classic = solana_testlib::account_json(&mint_account(spl_token_interface::ID));
    let addr = spawn_sponsored_server_with(
        pool.clone(),
        funder,
        sponsored_mocks(
            true,
            with_sell_account(
                solana_testlib::multiple_accounts_json([
                    classic.clone(),
                    classic,
                    serde_json::Value::Null,
                    solana_testlib::token_account_json(&buy_mint, &receiver),
                ]),
                &intent,
            ),
        ),
    )
    .await;

    let (status, _) = post_order(addr, transaction).await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let stored: Vec<u8> = sqlx::query_scalar("SELECT buy_token_account FROM solana.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, intent.buy.encode().1.to_bytes().to_vec());
}

/// A placement may name the wallet the buy token account belongs to: a
/// missing account at that wallet's associated token address is the
/// settlement's to create, like the owner's own, and the order reports the
/// wallet. An off-curve wallet derives like any other. The lookup answers
/// the sell and buy mints, the Clock sysvar, nothing for the account, then
/// the owner's sell token account.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_creates_a_receivers_missing_buy_token_account() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events \
         CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let receiver = solana_sdk::pubkey::Pubkey::find_program_address(&[b"vault"], &program_id()).0;
    let mut intent = sponsored_intent(owner.pubkey(), false);
    let buy_mint = intent.buy.encode().0;
    intent.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint: buy_mint,
            token_account: ata(receiver, buy_mint),
        },
    );
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let addr = spawn_placing_server(pool.clone(), funder, true, &intent).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({
            "partiallySignedTx": transaction,
            "receiver": receiver.to_string(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let uid: String = response.json().await.unwrap();
    assert_eq!(
        get_order(addr, &uid).await["receiver"],
        receiver.to_string()
    );
    let stored: Option<Vec<u8>> = sqlx::query_scalar("SELECT receiver FROM solana.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, Some(receiver.to_bytes().to_vec()));
}

/// Naming the owner as the receiver is the same as naming nobody: the order
/// is placed like one without a receiver and reports none. The lookup
/// answers the sell and buy mints, the Clock sysvar, nothing for the buy
/// account, then the owner's sell token account.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_treats_the_owner_as_no_receiver() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events \
         CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let intent = sponsored_intent(owner.pubkey(), false);
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let addr = spawn_placing_server(pool.clone(), funder, true, &intent).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({
            "partiallySignedTx": transaction,
            "receiver": owner.pubkey().to_string(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let uid: String = response.json().await.unwrap();
    assert!(get_order(addr, &uid).await["receiver"].is_null());
    let stored: Option<Vec<u8>> = sqlx::query_scalar("SELECT receiver FROM solana.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, None);
}

/// A receiver the buy token account does not belong to is refused: a wallet
/// whose associated token account is not the buy account, the owner's own
/// included, and a wallet other than the paid one for a native SOL buy. Each
/// lookup answers the mints, the Clock sysvar, nothing for the buy account or
/// wallet, then the owner's sell token account.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_refuses_a_receiver_the_buy_token_account_does_not_belong_to() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let classic = Some(mint_account(spl_token_interface::ID));
    let token_buy = (
        sponsored_intent(owner.pubkey(), false),
        accounts_response(&[classic.clone(), classic.clone(), None, None]),
    );
    let native_buy = (
        native_buy_intent(owner.pubkey(), 890_880),
        accounts_response(&[classic, None, None]),
    );
    for (intent, accounts) in [token_buy, native_buy] {
        let transaction = creation_tx(funder, &owner, &intent, vec![], true);
        let accounts = with_sell_account(accounts, &intent);
        let addr =
            spawn_sponsored_server_with(pool.clone(), funder, sponsored_mocks(true, accounts))
                .await;
        let (status, kind) = post_order_body(
            addr,
            serde_json::json!({
                "partiallySignedTx": transaction,
                "receiver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
            }),
        )
        .await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, "InvalidBuyTokenAccount")
        );
    }
}

/// Token-2022 mints place like classic ones: the delegation goes through
/// Token-2022, and the buy account is the owner's missing Token-2022
/// associated token account, which the settlement creates. The lookup
/// answers the sell and buy mints, the Clock sysvar, the buy token account,
/// then the owner's sell token account.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_accepts_token_2022_mints() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events \
         CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let mut intent = sponsored_intent(owner.pubkey(), false);
    let buy_mint = intent.buy.encode().0;
    intent.buy = cow_settlement_interface::data::intent::Asset::TokenProgram(
        cow_settlement_interface::data::intent::TokenAsset {
            mint: buy_mint,
            token_account:
                spl_associated_token_account_interface::address::get_associated_token_address_with_program_id(
                    &owner.pubkey(),
                    &buy_mint,
                    &spl_token_2022_interface::ID,
                ),
        },
    );
    let preparations = vec![
        spl_token_2022_interface::instruction::approve(
            &spl_token_2022_interface::ID,
            &intent.sell.token_account,
            &state_pda(),
            &owner.pubkey(),
            &[],
            intent.sell_amount.get(),
        )
        .unwrap(),
    ];
    let transaction = creation_tx(funder, &owner, &intent, preparations, true);
    let token_2022 = Some(mint_account(spl_token_2022_interface::ID));
    let addr = spawn_sponsored_server_with(
        pool.clone(),
        funder,
        sponsored_mocks(
            true,
            with_sell_account(
                accounts_response(&[token_2022.clone(), token_2022, None, None]),
                &intent,
            ),
        ),
    )
    .await;

    let (status, _) = post_order(addr, transaction).await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let stored: Vec<u8> = sqlx::query_scalar("SELECT buy_token_account FROM solana.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, intent.buy.encode().1.to_bytes().to_vec());
}

/// A native SOL buy lands without a buy account creation: the payout goes
/// to the wallet itself, and creates it when the lookup finds none. The
/// lookup answers the sell mint, nothing for the Clock sysvar and the wallet,
/// then the owner's sell token account.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_accepts_a_native_buy() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events \
         CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let intent = native_buy_intent(owner.pubkey(), 890_880);
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let addr = spawn_sponsored_server_with(
        pool.clone(),
        funder,
        sponsored_mocks(
            true,
            with_sell_account(
                accounts_response(&[Some(mint_account(spl_token_interface::ID)), None, None]),
                &intent,
            ),
        ),
    )
    .await;

    let (status, _) = post_order(addr, transaction).await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let (buy_token, buy_token_account): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT buy_token, buy_token_account FROM solana.orders")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(buy_token, [0; 32]);
    assert_eq!(buy_token_account, owner.pubkey().to_bytes());
}

/// The document a placement carries is stored with the order: the order
/// reports it as `fullAppData`, and the app data endpoint serves it by hash.
/// A later placement names the hash alone, a hash nothing is stored under is
/// refused.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_create_order_stores_the_app_data() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.app_data CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let owner = solana_sdk::signer::keypair::Keypair::new();
    let document = r#"{"appCode":"CoW Swap","metadata":{"quote":{"slippageBips":50}}}"#;
    let hash = app_data::hash_full_app_data(document.as_bytes());
    let hash_hex = const_hex::encode_prefixed(hash);
    let mut intent = sponsored_intent(owner.pubkey(), false);
    intent.app_data = hash;
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let addr = spawn_placing_server(pool.clone(), funder, true, &intent).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({
            "partiallySignedTx": transaction,
            "appData": document,
            "appDataHash": hash_hex,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let uid: String = response.json().await.unwrap();

    let order = get_order(addr, &uid).await;
    assert_eq!(order["appData"], hash_hex);
    assert_eq!(order["fullAppData"], document);
    let response = reqwest::get(format!("http://{addr}/api/v1/app_data/{hash_hex}"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let registered: serde_json::Value = response.json().await.unwrap();
    assert_eq!(registered, serde_json::json!({ "fullAppData": document }));

    // Each sponsored server answers its chain probes once.
    intent.valid_to += 1;
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let addr = spawn_placing_server(pool.clone(), funder, true, &intent).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/orders"))
        .json(&serde_json::json!({ "partiallySignedTx": transaction, "appData": hash_hex }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let uid: String = response.json().await.unwrap();
    assert_eq!(get_order(addr, &uid).await["fullAppData"], document);

    intent.app_data = [0x77; 32];
    let transaction = creation_tx(funder, &owner, &intent, vec![], true);
    let addr = spawn_sponsored_server(pool, funder, true).await;
    for body in [
        serde_json::json!({ "partiallySignedTx": transaction }),
        serde_json::json!({
            "partiallySignedTx": transaction,
            "appData": const_hex::encode_prefixed([0x77; 32]),
        }),
    ] {
        let (status, kind) = post_order_body(addr, body).await;
        assert_eq!(
            (status, kind.as_str()),
            (reqwest::StatusCode::BAD_REQUEST, "InvalidAppData")
        );
    }
}

async fn get_order(addr: SocketAddr, uid: &str) -> serde_json::Value {
    let response = reqwest::get(format!("http://{addr}/api/v1/orders/{uid}"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json().await.unwrap()
}

async fn get_status(addr: SocketAddr, uid: &str) -> serde_json::Value {
    let response = reqwest::get(format!("http://{addr}/api/v1/orders/{uid}/status"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json().await.unwrap()
}

/// A pending sponsored creation reads as expired once the chain passes its
/// block height. The sponsored server's mock answers `getBlockHeight` with
/// 100, once, so every read goes through a fresh server.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_orders_report_a_dead_creation_as_expired() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.trades CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    let owner = solana_sdk::pubkey::Pubkey::new_unique();
    let order = db::SponsoredOrder {
        uid: ByteArray([0x11; 32]),
        owner: ByteArray(owner.to_bytes()),
        receiver: None,
        sell_token: ByteArray([0x66; 32]),
        buy_token: ByteArray([0x55; 32]),
        sell_token_account: ByteArray([0x33; 32]),
        buy_token_account: ByteArray([0x22; 32]),
        sell_amount: 1_000,
        buy_amount: 2_000,
        valid_to: u32::MAX,
        kind: OrderKind::Sell,
        partially_fillable: false,
        app_data: ByteArray([0x44; 32]),
        order_pda: ByteArray([0xB0; 32]),
        presigned_transaction: vec![0xC0; 128],
        last_valid_block_height: 100,
    };
    db::insert_sponsored_order(&pool, &order, None, "{}")
        .await
        .unwrap();
    let funder = solana_sdk::pubkey::Pubkey::new_unique();
    let uid = format!("0x{}", "11".repeat(32));

    // Alive at the deadline.
    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    let json = get_order(addr, &uid).await;
    assert_eq!(json["status"], "open");
    assert_eq!(json["lastValidBlockHeight"], 100);
    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    assert_eq!(get_status(addr, &uid).await["type"], "scheduled");

    sqlx::query("UPDATE solana.orders SET last_valid_block_height = 99")
        .execute(&pool)
        .await
        .unwrap();
    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    let json = get_order(addr, &uid).await;
    assert_eq!(json["status"], "expired");

    // An `invalid` event alone reads as `open`, expiry outranks it.
    sqlx::query(
        "INSERT INTO solana.order_events (order_uid, timestamp, label) VALUES ($1, now(), $2)",
    )
    .bind(order.uid)
    .bind(OrderEventLabel::Invalid)
    .execute(&pool)
    .await
    .unwrap();
    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    assert_eq!(get_status(addr, &uid).await["type"], "expired");

    let addr = spawn_sponsored_server(pool.clone(), funder, true).await;
    let listed: Vec<serde_json::Value> =
        reqwest::get(format!("http://{addr}/api/v1/account/{owner}/orders"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["status"], "expired");
}

/// Spawn the API server over `pool`, without sponsoring.
async fn spawn_server_on(pool: PgPool) -> SocketAddr {
    let api = Api {
        pool,
        ..mock_api().await
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    addr
}

async fn put_app_data(
    addr: SocketAddr,
    path: &str,
    document: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .put(format!("http://{addr}{path}"))
        .json(&serde_json::json!({ "fullAppData": document }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

/// The app data endpoints validate before touching the database: a document
/// that is not a JSON object or over the size limit, a hash the document
/// does not hash to, and a malformed hash are refused without a live pool.
#[tokio::test]
async fn app_data_rejects_invalid_uploads() {
    let addr = spawn_server().await;
    let oversized = format!(r#"{{"a":"{}"}}"#, "x".repeat(8192));
    let other = format!("/api/v1/app_data/0x{}", "11".repeat(32));
    for (path, document, expected) in [
        ("/api/v1/app_data", "not json", "AppDataInvalid"),
        ("/api/v1/app_data", "[]", "AppDataInvalid"),
        ("/api/v1/app_data", oversized.as_str(), "AppDataInvalid"),
        (other.as_str(), "{}", "AppDataHashMismatch"),
        ("/api/v1/app_data/0x11", "{}", "InvalidAppDataHash"),
    ] {
        let (status, json) = put_app_data(addr, path, document).await;
        assert_eq!(
            (status, json["errorType"].as_str()),
            (reqwest::StatusCode::BAD_REQUEST, Some(expected)),
            "{path} {document}"
        );
    }
    let response = reqwest::get(format!("http://{addr}/api/v1/app_data/zz"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["errorType"], "InvalidAppDataHash");
}

/// A new document answers `201` with its hash, the same document again
/// `200`, with or without the hash in the path, and the document reads back
/// by its hash. A hash another document is stored under refuses the upload.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_app_data_round_trips() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    sqlx::query("TRUNCATE solana.app_data")
        .execute(&pool)
        .await
        .unwrap();
    let addr = spawn_server_on(pool.clone()).await;
    let document = r#"{"appCode":"CoW Swap","metadata":{}}"#;
    let hash = const_hex::encode_prefixed(app_data::hash_full_app_data(document.as_bytes()));
    let by_hash = format!("/api/v1/app_data/{hash}");

    let (status, json) = put_app_data(addr, "/api/v1/app_data", document).await;
    assert_eq!(
        (status, &json),
        (reqwest::StatusCode::CREATED, &serde_json::json!(hash))
    );
    let (status, json) = put_app_data(addr, "/api/v1/app_data", document).await;
    assert_eq!(
        (status, &json),
        (reqwest::StatusCode::OK, &serde_json::json!(hash))
    );
    let (status, json) = put_app_data(addr, &by_hash, document).await;
    assert_eq!(
        (status, &json),
        (reqwest::StatusCode::OK, &serde_json::json!(hash))
    );

    let response = reqwest::get(format!("http://{addr}{by_hash}"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json, serde_json::json!({ "fullAppData": document }));
    let response = reqwest::get(format!(
        "http://{addr}/api/v1/app_data/0x{}",
        "22".repeat(32)
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    // A quote resolves a hash to the stored document and refuses an unknown
    // one, like a placement does.
    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body["appData"] = serde_json::json!(hash);
    let (status, kind) = post_quote(addr, body).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::NOT_FOUND, "NoLiquidity")
    );
    let mut body = quote_body(serde_json::json!({"validFor": 1800}));
    body["appData"] = serde_json::json!(format!("0x{}", "22".repeat(32)));
    let (status, kind) = post_quote(addr, body).await;
    assert_eq!(
        (status, kind.as_str()),
        (reqwest::StatusCode::BAD_REQUEST, "InvalidAppData")
    );

    // Only a keccak256 collision reaches this reply, so the row is seeded.
    sqlx::query("INSERT INTO solana.app_data (contract_app_data, full_app_data) VALUES ($1, $2)")
        .bind(ByteArray(app_data::hash_full_app_data(b"{}")))
        .bind(br#"{"a":1}"#.as_slice())
        .execute(&pool)
        .await
        .unwrap();
    let (status, json) = put_app_data(
        addr,
        &format!("/api/v1/app_data/{EMPTY_APP_DATA_HASH}"),
        "{}",
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(json["errorType"], "AppDataMismatch");
}

/// A server that decides the quotes of orders created on chain, asking
/// `quoter` for the fresh ones. It has no sponsoring.
async fn spawn_on_chain_quoting_server(pool: PgPool, quoter: Quoter) {
    let api = Api {
        pool,
        quoter,
        on_chain_quote_interval: Some(Duration::from_millis(20)),
        ..mock_api().await
    };
    let (listener, _) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
}

/// A quoter whose only driver has no route.
async fn routeless_quoter() -> Quoter {
    let driver = spawn_routeless_driver().await;
    Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    )
}

/// Empty the order and quote tables.
async fn wipe_orders_and_quotes(pool: &PgPool) {
    sqlx::query(
        "TRUNCATE solana.order_pda, solana.orders, solana.order_quotes, solana.order_events, \
         solana.quotes CASCADE",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// The mints of the orders [`insert_on_chain_order`] stores.
const ON_CHAIN_SELL_TOKEN: [u8; 32] = [0x66; 32];
const ON_CHAIN_BUY_TOKEN: [u8; 32] = [0x55; 32];

/// Store a sell order as the indexer stores one created on chain: `age` old
/// and waiting for its quote decision.
async fn insert_on_chain_order(
    pool: &PgPool,
    uid: [u8; 32],
    sell_amount: u64,
    buy_amount: u64,
    valid_to: u32,
    age: Duration,
) {
    sqlx::query(
        r#"
INSERT INTO solana.orders (uid, owner, sell_token, buy_token, sell_token_account,
    buy_token_account, sell_amount, buy_amount, valid_to, kind,
    partially_fillable, app_data, creation_timestamp, order_pda, quote_pending)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'sell'::solana.OrderKind, false, $10,
        now() - make_interval(secs => $11), $1, true)
        "#,
    )
    .bind(ByteArray(uid))
    .bind(ByteArray([0xAA; 32]))
    .bind(ByteArray(ON_CHAIN_SELL_TOKEN))
    .bind(ByteArray(ON_CHAIN_BUY_TOKEN))
    .bind(ByteArray([0x33; 32]))
    .bind(ByteArray([0x22; 32]))
    .bind(sqlx::types::BigDecimal::from(sell_amount))
    .bind(sqlx::types::BigDecimal::from(buy_amount))
    .bind(i64::from(valid_to))
    .bind(ByteArray([0; 32]))
    .bind(age.as_secs_f64())
    .execute(pool)
    .await
    .unwrap();
}

/// Record that the creation transaction of the order named `quote_id` in its
/// memo.
async fn name_quote_in_memo(pool: &PgPool, uid: [u8; 32], quote_id: i64) {
    sqlx::query(
        "INSERT INTO solana.order_pda (order_uid, created_by, quote_id) VALUES ($1, $2, $3)",
    )
    .bind(ByteArray(uid))
    .bind(ByteArray([0xAA; 32]))
    .bind(quote_id)
    .execute(pool)
    .await
    .unwrap();
}

/// A stored quote selling `sell_amount` of the on-chain orders' pair, valid
/// for `seconds` from now, already expired when negative.
fn on_chain_pair_quote(sell_amount: u64, buy_amount: u64, seconds: i64) -> db::Quote {
    db::Quote {
        sell_token: ByteArray(ON_CHAIN_SELL_TOKEN),
        buy_token: ByteArray(ON_CHAIN_BUY_TOKEN),
        sell_amount,
        buy_amount,
        network_fee: 0,
        sell_token_price: 1_000_000_000_000_000,
        buy_token_price: 1_000_000_000_000_000,
        kind: OrderKind::Sell,
        solver: ByteArray([0xDD; 32]),
        verified: false,
        expiration: chrono::Utc::now() + chrono::Duration::seconds(seconds),
    }
}

/// Wait for the order's quote decision and answer the id of the quote it
/// was linked to, `None` when it was decided without one.
async fn quote_decision(pool: &PgPool, uid: [u8; 32]) -> Option<i64> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pending: bool =
                sqlx::query_scalar("SELECT quote_pending FROM solana.orders WHERE uid = $1")
                    .bind(ByteArray(uid))
                    .fetch_one(pool)
                    .await
                    .unwrap();
            if !pending {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("quote decided before the timeout");
    sqlx::query_scalar("SELECT quote_id FROM solana.order_quotes WHERE order_uid = $1")
        .bind(ByteArray(uid))
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|id: Option<i64>| id.expect("a linked quote keeps its id"))
}

/// The `orderbook_orders` count of orders created as `kind`, read until it
/// reaches `expected` or a second passes, since the count lags the stored
/// decision.
async fn orders_created(kind: &str, expected: u64) -> Option<u64> {
    let series = format!(r#"orderbook_orders{{kind="{kind}",operation="created"}}"#);
    let read = || {
        observe::metrics::encode(observe::metrics::get_registry())
            .lines()
            .find_map(|line| line.strip_prefix(series.as_str())?.trim().parse().ok())
    };
    for _ in 0..50 {
        if read() == Some(expected) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    read()
}

/// An order created on chain is linked to the best stored quote of its pair,
/// side and amount, by an orderbook without sponsoring too.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_links_the_best_stored_quote() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_100, 60))
        .await
        .unwrap();
    let best = db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_500, 60))
        .await
        .unwrap();
    db::save_quote(&pool, &on_chain_pair_quote(999, 9_000, 60))
        .await
        .unwrap();
    let uid = [0x11; 32];
    insert_on_chain_order(&pool, uid, 1_000, 2_000, u32::MAX, Duration::from_secs(1)).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, uid).await, Some(best));
    let (buy_amount, verified): (String, bool) =
        sqlx::query_as("SELECT buy_amount::text, verified FROM solana.order_quotes")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((buy_amount.as_str(), verified), ("2500", false));
}

/// A stored quote counts for an order created on chain when it was live as
/// the indexer stored the order, however late the orderbook gets to it. One
/// that had expired by then does not.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_takes_stored_quotes_as_of_its_creation() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    // Expired 5 s ago: live for the order stored 30 s ago.
    let live_then = db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_500, -5))
        .await
        .unwrap();
    let early = [0x11; 32];
    insert_on_chain_order(
        &pool,
        early,
        1_000,
        2_000,
        u32::MAX,
        Duration::from_secs(30),
    )
    .await;
    // Expired 10 s ago: dead for the order stored 5 s ago.
    db::save_quote(&pool, &on_chain_pair_quote(2_000, 5_000, -10))
        .await
        .unwrap();
    let late = [0x12; 32];
    insert_on_chain_order(&pool, late, 2_000, 4_000, u32::MAX, Duration::from_secs(5)).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, early).await, Some(live_then));
    assert_eq!(quote_decision(&pool, late).await, None);
}

/// An order created on chain that no stored quote matches is quoted afresh,
/// and the fresh quote is stored and linked.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_links_a_fresh_quote() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let solver = solana_sdk::pubkey::Pubkey::new_unique();
    let driver = spawn_mock_driver(serde_json::json!({
        "sellAmount": "10000000",
        "buyAmount": "3461207",
        "solver": solver.to_string(),
        "networkFee": "6400",
    }))
    .await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    let uid = [0x11; 32];
    insert_on_chain_order(
        &pool,
        uid,
        10_000_000,
        1_000_000,
        u32::MAX,
        Duration::from_secs(1),
    )
    .await;

    spawn_on_chain_quoting_server(pool.clone(), quoter).await;

    let linked = quote_decision(&pool, uid).await;
    let stored: (i64, String, Vec<u8>) =
        sqlx::query_as("SELECT id, buy_amount::text, solver FROM solana.quotes")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(linked, Some(stored.0));
    assert_eq!(stored.1, "3461207");
    assert_eq!(stored.2, solver.to_bytes().to_vec());
    assert_eq!(orders_created("market", 1).await, Some(1));
}

/// An order created on chain that no driver routes is decided without a
/// quote.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_without_a_route_is_decided_unquoted() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let uid = [0x11; 32];
    insert_on_chain_order(&pool, uid, 1_000, 2_000, u32::MAX, Duration::from_secs(1)).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, uid).await, None);
    assert_eq!(orders_created("limit", 1).await, Some(1));
}

/// An order created on chain whose quote fails is decided without a quote
/// all the same: it exists and cannot be refused.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_is_decided_when_its_quote_fails() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let uid = [0x11; 32];
    insert_on_chain_order(&pool, uid, 1_000, 2_000, u32::MAX, Duration::from_secs(1)).await;

    spawn_on_chain_quoting_server(pool.clone(), dead_quoter()).await;

    assert_eq!(quote_decision(&pool, uid).await, None);
}

/// An order created on chain is quoted once, however many polls pass while
/// its quote is on the way.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_is_quoted_once_while_its_quote_is_slow() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let driver = spawn_mock_driver_after(
        Duration::from_millis(300),
        serde_json::json!({
            "sellAmount": "10000000",
            "buyAmount": "3461207",
            "solver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
            "networkFee": "6400",
        }),
    )
    .await;
    let quoter = Quoter::new(
        vec![format!("http://{driver}/").parse().unwrap()],
        Duration::from_secs(1),
    );
    let uid = [0x11; 32];
    insert_on_chain_order(
        &pool,
        uid,
        10_000_000,
        1_000_000,
        u32::MAX,
        Duration::from_secs(1),
    )
    .await;

    spawn_on_chain_quoting_server(pool.clone(), quoter).await;

    assert!(quote_decision(&pool, uid).await.is_some());
    // Long enough for a quote started by a later poll to be stored too.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let quotes: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.quotes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(quotes, 1);
}

/// Several orderbooks on one database quote an order created on chain once:
/// the one holding the leader lock quotes, the others stand by.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_is_quoted_by_one_of_several_orderbooks() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let driver = spawn_mock_driver_after(
        Duration::from_millis(300),
        serde_json::json!({
            "sellAmount": "10000000",
            "buyAmount": "3461207",
            "solver": solana_sdk::pubkey::Pubkey::new_unique().to_string(),
            "networkFee": "6400",
        }),
    )
    .await;
    let quoter = || {
        Quoter::new(
            vec![format!("http://{driver}/").parse().unwrap()],
            Duration::from_secs(1),
        )
    };
    let uid = [0x11; 32];
    insert_on_chain_order(
        &pool,
        uid,
        10_000_000,
        1_000_000,
        u32::MAX,
        Duration::from_secs(1),
    )
    .await;

    spawn_on_chain_quoting_server(pool.clone(), quoter()).await;
    spawn_on_chain_quoting_server(pool.clone(), quoter()).await;

    assert!(quote_decision(&pool, uid).await.is_some());
    // Long enough for the quote of a second orderbook to be stored too.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let quotes: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.quotes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(quotes, 1);
}

/// An expired order created on chain is not quoted: it stays as it is while
/// a live one stored after it is decided.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_expired_on_chain_order_is_not_quoted() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let expired = [0x11; 32];
    insert_on_chain_order(&pool, expired, 1_000, 2_000, 500, Duration::from_secs(2)).await;
    let live = [0x12; 32];
    insert_on_chain_order(&pool, live, 1_000, 2_000, u32::MAX, Duration::from_secs(1)).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, live).await, None);
    let pending: bool =
        sqlx::query_scalar("SELECT quote_pending FROM solana.orders WHERE uid = $1")
            .bind(ByteArray(expired))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(pending);
}

/// An order created on chain is linked to the quote its creation memo names,
/// whatever better stored quote matches it.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_links_the_quote_its_memo_names() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let named = db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_100, 60))
        .await
        .unwrap();
    db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_500, 60))
        .await
        .unwrap();
    let uid = [0x11; 32];
    insert_on_chain_order(&pool, uid, 1_000, 2_000, u32::MAX, Duration::from_secs(1)).await;
    name_quote_in_memo(&pool, uid, named).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, uid).await, Some(named));
}

/// An order created on chain whose memo names a quote of another amount is
/// quoted afresh. The stored quote matching it is not taken in its place.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_naming_a_mismatched_quote_is_quoted_afresh() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    let mismatched = db::save_quote(&pool, &on_chain_pair_quote(999, 9_000, 60))
        .await
        .unwrap();
    db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_500, 60))
        .await
        .unwrap();
    let uid = [0x11; 32];
    insert_on_chain_order(&pool, uid, 1_000, 2_000, u32::MAX, Duration::from_secs(1)).await;
    name_quote_in_memo(&pool, uid, mismatched).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, uid).await, None);
}

/// The quote a creation memo names counts when it was live as the indexer
/// stored the order, like a stored quote the search finds.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_on_chain_order_takes_its_memo_quote_as_of_its_creation() {
    let pool = PgPool::connect("postgresql://").await.unwrap();
    wipe_orders_and_quotes(&pool).await;
    // Expired 5 s ago: live for the order stored 30 s ago.
    let named = db::save_quote(&pool, &on_chain_pair_quote(1_000, 2_500, -5))
        .await
        .unwrap();
    let uid = [0x11; 32];
    insert_on_chain_order(&pool, uid, 1_000, 2_000, u32::MAX, Duration::from_secs(30)).await;
    name_quote_in_memo(&pool, uid, named).await;

    spawn_on_chain_quoting_server(pool.clone(), routeless_quoter().await).await;

    assert_eq!(quote_decision(&pool, uid).await, Some(named));
}
