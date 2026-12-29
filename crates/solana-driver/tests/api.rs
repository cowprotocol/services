//! Integration tests for the HTTP API server.

use {
    base64::Engine,
    cow_settlement_interface::{
        data::intent::{
            Asset,
            ENCODED_NATIVE_SOL_TRANSFER,
            Flags,
            OrderIntent,
            OrderKind,
            TokenAsset,
        },
        pda::order::find_order_pda,
        token_program::TokenProgram,
    },
    cow_solana_rpc::{CommitmentConfig, Mocks, MocksMap, RpcRequest, SIMULATE_BUNDLE, SolanaRPC},
    solana_driver::{
        domain::{priority_fee::PriorityFeePolicy, solver_fee::SolverFee},
        infra::{
            api::Api,
            blockchain::{Solana, associated_token_address},
            config::{self, FeeHandler},
            solver::Solver,
        },
    },
    solana_sdk::{
        account::Account,
        message::VersionedMessage,
        program_pack::Pack,
        pubkey::Pubkey,
        rent::Rent,
        signature::Signature,
        transaction::VersionedTransaction,
    },
    solana_system_interface::instruction::transfer,
    solana_testlib::{account_json, mint_account_json, multiple_accounts_json, temp_keypair},
    solana_token::quote::QuoteOrder,
    spl_token_interface::native_mint,
    std::{
        net::SocketAddr,
        num::NonZero,
        sync::{Arc, Mutex},
        time::Duration,
    },
    tokio_util::sync::CancellationToken,
};

fn pubkey(byte: u8) -> Pubkey {
    Pubkey::new_from_array([byte; 32])
}

/// Order intent used by the literal `/solve` request and the settle test.
/// The buy token account is the owner's associated token account, the one
/// the settlement creates when the mock RPC answers "absent".
fn test_order_intent() -> OrderIntent {
    OrderIntent {
        owner: pubkey(0x22),
        sell: TokenAsset {
            mint: pubkey(0x33),
            token_account: pubkey(0x55),
        },
        buy: Asset::TokenProgram(TokenAsset {
            mint: pubkey(0x44),
            token_account: buy_token_account(),
        }),
        sell_amount: NonZero::new(1_000).unwrap(),
        buy_amount: NonZero::new(2_000).unwrap(),
        // Far future so the settle path's order-expiry check passes.
        valid_to: u32::MAX,
        flags: Flags {
            kind: OrderKind::Sell,
            partially_fillable: false,
        },
        app_data: [0; 32],
    }
}

/// The autopilot's own literal order uid, derived from the canonical order
/// intent so it passes settlement validation.
fn uid() -> String {
    format!(
        "0x{}",
        const_hex::encode(test_order_intent().uid().to_bytes())
    )
}

fn buy_token_account() -> Pubkey {
    associated_token_address(&pubkey(0x22), &pubkey(0x44), TokenProgram::SplToken)
}

/// A blockchain adapter that already knows the test order's mints as SPL
/// Token mints, so that the mock RPC's answer to every account lookup,
/// "absent", only ever reaches the token accounts. `mocks` answers the other
/// requests.
async fn blockchain_with(mocks: impl Into<MocksMap>) -> Arc<Solana> {
    blockchain_with_bundle_endpoints(mocks, Vec::new()).await
}

/// Like [`blockchain_with`], but sends bundles to `endpoints`.
async fn blockchain_with_bundle_endpoints(
    mocks: impl Into<MocksMap>,
    endpoints: Vec<SolanaRPC>,
) -> Arc<Solana> {
    let mut mocks = mocks.into();
    // The mint lookup below runs first, ahead of the lookups `mocks` answers.
    mocks
        .0
        .entry(RpcRequest::GetMultipleAccounts)
        .or_default()
        .push_front(multiple_accounts_json([
            mint_account_json(),
            mint_account_json(),
        ]));
    let blockchain = Solana::new(SolanaRPC::new_mock_with_mocks_map(mocks), program_id())
        .with_bundle_endpoints(endpoints);
    blockchain
        .token_programs([pubkey(0x33), pubkey(0x44)])
        .await
        .unwrap();
    Arc::new(blockchain)
}

/// Pays whatever the mock RPC reports, at the runtime ceiling for an
/// undeclared limit, and never refuses.
fn priority_fee() -> PriorityFeePolicy {
    PriorityFeePolicy {
        percentile: 50,
        recent_slots: 150,
        min_compute_unit_price: 0,
        max_priority_fee_lamports: u64::MAX,
        default_compute_unit_limit: 1_400_000,
        compute_unit_limit_headroom_percent: 10,
        compute_unit_limit_headroom_units: 20_000,
    }
}

async fn api_with(solvers: Vec<Solver>, mocks: impl Into<MocksMap>) -> Api {
    Api {
        addr: "0.0.0.0:0".parse().unwrap(),
        blockchain: blockchain_with(mocks).await,
        solvers,
        priority_fee: priority_fee(),
        bundles: None,
    }
}

fn tip_account() -> Pubkey {
    pubkey(0x77)
}

/// Bundle settings with a tip of `tip_lamports`. The blockchain adapter holds
/// the endpoints, so the list here stays empty.
fn bundles(tip_lamports: u64) -> config::Bundles {
    config::Bundles {
        endpoints: Vec::new(),
        api_key: None,
        tip_accounts: vec![tip_account()],
        tip_lamports,
        landing_slots: 8,
    }
}

/// Asserts the transaction's last instruction is `payer`'s tip of `lamports`.
fn assert_tips(transaction: &VersionedTransaction, payer: Pubkey, lamports: u64) {
    let keys = transaction.message.static_account_keys();
    let key = |index: &u8| keys[usize::from(*index)];
    let instructions = transaction.message.instructions();
    let last = instructions.last().unwrap();
    let tip = transfer(&payer, &tip_account(), lamports);
    assert_eq!(key(&last.program_id_index), tip.program_id);
    let accounts: Vec<Pubkey> = last.accounts.iter().map(key).collect();
    assert_eq!(accounts, [payer, tip_account()]);
    assert_eq!(last.data, tip.data);
}

/// The transaction a JSON-RPC request carries base64-encoded.
fn decoded(transaction: &serde_json::Value) -> VersionedTransaction {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(transaction.as_str().unwrap())
        .unwrap();
    wincode::deserialize(&bytes).unwrap()
}

/// A local bundle endpoint that records each request's API key and body. It
/// accepts every bundle and answers a `sendTransaction` with the
/// transaction's signature, as a node does.
async fn spawn_bundle_endpoint() -> (url::Url, Arc<Mutex<Vec<(String, serde_json::Value)>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(
            move |headers: axum::http::HeaderMap,
                  axum::Json(request): axum::Json<serde_json::Value>| {
                let api_key = headers
                    .get("x-api-key")
                    .and_then(|key| key.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let result = match request["method"].as_str() {
                    Some("sendTransaction") => {
                        decoded(&request["params"][0]).signatures[0].to_string()
                    }
                    _ => "bundle id".to_owned(),
                };
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "result": result,
                    "id": request["id"],
                });
                recorded.lock().unwrap().push((api_key, request));
                async move { axum::Json(response) }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}").parse().unwrap(), requests)
}

/// Mocks pricing every unit at 10_000 micro-lamports and passing the bundle
/// simulation at `units`.
fn simulation_mocks(units: u64) -> Mocks {
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    mocks.insert(
        SIMULATE_BUNDLE,
        serde_json::json!({
            "context": { "slot": 1 },
            "value": { "transactionResults": [
                { "err": null, "logs": [], "unitsConsumed": units },
            ] },
        }),
    );
    mocks
}

/// Spawn the API server on an ephemeral port and return its bound address.
async fn spawn_server(solvers: Vec<Solver>) -> SocketAddr {
    spawn_server_with_mocks(solvers, Mocks::new()).await
}

async fn spawn_server_with_mocks(solvers: Vec<Solver>, mocks: impl Into<MocksMap>) -> SocketAddr {
    spawn_api(api_with(solvers, mocks).await).await
}

async fn spawn_server_with_policy(
    solvers: Vec<Solver>,
    mocks: impl Into<MocksMap>,
    priority_fee: PriorityFeePolicy,
) -> SocketAddr {
    spawn_api(Api {
        priority_fee,
        ..api_with(solvers, mocks).await
    })
    .await
}

async fn spawn_api(api: Api) -> SocketAddr {
    let (listener, addr) = api.bind().await.unwrap();
    // The test never cancels this token, so the server stays alive.
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });
    addr
}

/// A tiny axum server that returns a fixed `/solve` response. It stands in
/// for a solver engine.
async fn spawn_mock_solver_engine(response: serde_json::Value) -> SocketAddr {
    spawn_recording_solver_engine(response).await.0
}

/// A mock solver engine that also records the last `/solve` request body it
/// received.
async fn spawn_recording_solver_engine(
    response: serde_json::Value,
) -> (SocketAddr, Arc<Mutex<Option<serde_json::Value>>>) {
    let requests = Arc::new(Mutex::new(None));
    let recorded = Arc::clone(&requests);
    let app = axum::Router::new().route(
        "/solve",
        axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
            let response = response.clone();
            *recorded.lock().unwrap() = Some(request);
            async move { axum::Json(response) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, requests)
}

/// A solver client whose on-chain identity is a freshly generated keypair,
/// so the test can register a matching settlement signer. Its engine prices
/// the execution costs in, so fills come back as the engine reports them.
async fn solver_with_keypair(addr: SocketAddr) -> (Solver, Pubkey) {
    solver_with(addr, FeeHandler::Solver, 0).await
}

/// A solver client whose fills the driver cuts, by `solver_fee_bps` and the
/// execution costs.
async fn solver_with_fee(addr: SocketAddr, solver_fee_bps: u16) -> (Solver, Pubkey) {
    solver_with(addr, FeeHandler::Driver, solver_fee_bps).await
}

async fn solver_with(
    addr: SocketAddr,
    fee_handler: FeeHandler,
    solver_fee_bps: u16,
) -> (Solver, Pubkey) {
    let keypair_file = temp_keypair();
    let keypair_path = keypair_file.path().to_path_buf();
    let solver = Solver::new(&config::Solver {
        name: "mock".to_owned(),
        endpoint: format!("http://{addr}").parse().unwrap(),
        signer: cow_solana_signer::Config::Keypair(keypair_path),
        solve_every_nth_auction: None,
        fee_handler,
        solver_fee_bps: (solver_fee_bps > 0).then(|| SolverFee::try_from(solver_fee_bps).unwrap()),
        max_native_shortfall_bps: None,
    })
    .await
    .expect("solver construction should succeed");
    let account = solver.pubkey();
    (solver, account)
}

/// A solver client pointing at a dead endpoint (no listener).
async fn dead_solver() -> (Solver, Pubkey) {
    solver_with_keypair("127.0.0.1:1".parse().unwrap()).await
}

/// A dead-endpoint solver throttled to one solve in the given stride.
async fn throttled_dead_solver(stride: u64) -> Solver {
    let keypair_file = temp_keypair();
    Solver::new(&config::Solver {
        name: "mock".to_owned(),
        endpoint: "http://127.0.0.1:1".parse().unwrap(),
        signer: cow_solana_signer::Config::Keypair(keypair_file.path().to_path_buf()),
        solve_every_nth_auction: NonZero::new(stride),
        fee_handler: FeeHandler::Solver,
        solver_fee_bps: None,
        max_native_shortfall_bps: None,
    })
    .await
    .expect("solver construction should succeed")
}

/// The settlement program the tests run against: not the id the interface
/// crate was compiled for, so a crate constant leaking into the encoding
/// fails.
fn program_id() -> Pubkey {
    Pubkey::new_from_array([0x53; 32])
}

fn order_pda() -> Pubkey {
    find_order_pda(&program_id(), &test_order_intent().uid()).0
}

/// The autopilot's own literal `/solve` request JSON.
///
/// The deadline is computed relative to now so the request is always
/// solvable, regardless of when the test runs.
fn solve_request() -> serde_json::Value {
    let deadline = chrono::Utc::now() + chrono::Duration::minutes(5);
    serde_json::json!({
        "id": 7,
        "deadline": deadline.to_rfc3339(),
        "orders": [{
            "uid": uid(),
            "owner": pubkey(0x22).to_string(),
            "sellToken": pubkey(0x33).to_string(),
            "buyToken": pubkey(0x44).to_string(),
            "sellTokenAccount": pubkey(0x55).to_string(),
            "buyTokenAccount": buy_token_account().to_string(),
            "sellAmount": "1000",
            "buyAmount": "2000",
            "validTo": u32::MAX,
            "kind": "sell",
            "partiallyFillable": false,
            "orderPda": order_pda().to_string(),
            "appData": "0x0000000000000000000000000000000000000000000000000000000000000000",
        }]
    })
}

/// A solver-engine `/solve` response with one solution per `(id,
/// sell_price)` pair. The `sell_price` sets the clearing price of the sell
/// mint, so `executedBuy` identifies which payload survives an id collision.
fn engine_response(solutions: &[(u64, &str)]) -> serde_json::Value {
    let solutions: Vec<serde_json::Value> = solutions
        .iter()
        .map(|(id, sell_price)| {
            serde_json::json!({
                "id": id,
                "prices": {
                    (pubkey(0x33).to_string()): sell_price,
                    (pubkey(0x44).to_string()): "1000",
                },
                "trades": [{
                    "orderUid": uid(),
                    "executedAmount": "1000",
                }],
                "interactions": [],
            })
        })
        .collect();
    serde_json::json!({ "solutions": solutions })
}

/// POST the standard solve request and return the parsed response body.
async fn call_solve(addr: SocketAddr) -> serde_json::Value {
    call_solve_with(addr, solve_request()).await
}

async fn call_solve_with(addr: SocketAddr, request: serde_json::Value) -> serde_json::Value {
    let response = post_solve(addr, &request).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json().await.unwrap()
}

/// Post a `/solve` and return the HTTP status, without asserting on it.
async fn solve_status(addr: SocketAddr) -> reqwest::StatusCode {
    post_solve(addr, &solve_request()).await.status()
}

/// The standard solve request with its order partially fillable, of the given
/// kind, and `executed` already filled, plus the order's uid, which the flags
/// change.
fn partial_fill_request(kind: OrderKind, executed: &str) -> (String, serde_json::Value) {
    let intent = OrderIntent {
        flags: Flags {
            kind,
            partially_fillable: true,
        },
        ..test_order_intent()
    };
    let uid = format!("0x{}", const_hex::encode(intent.uid().to_bytes()));
    let order_pda = find_order_pda(&program_id(), &intent.uid()).0;
    let mut request = solve_request();
    let order = &mut request["orders"][0];
    order["uid"] = serde_json::json!(uid);
    order["orderPda"] = serde_json::json!(order_pda.to_string());
    order["kind"] = serde_json::json!(match kind {
        OrderKind::Sell => "sell",
        OrderKind::Buy => "buy",
    });
    order["partiallyFillable"] = serde_json::json!(true);
    order["executed"] = serde_json::json!(executed);
    (uid, request)
}

/// The solution ids in a `/solve` response body, in response order.
fn response_ids(body: &serde_json::Value) -> Vec<u64> {
    body["solutions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|solution| solution["solutionId"].as_u64().unwrap())
        .collect()
}

/// The standard solve request with its order not created on chain yet, so
/// it carries the owner-signed creation transaction.
fn sponsored_solve_request() -> serde_json::Value {
    let mut request = solve_request();
    request["orders"][0]["creation"] = base64::engine::general_purpose::STANDARD
        .encode(wincode::serialize(&VersionedTransaction::default()).unwrap())
        .into();
    request
}

/// Settle `solution_id` of auction 7 with a submission deadline far off.
async fn call_settle(addr: SocketAddr, solution_id: u64) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/mock/settle"))
        .json(&serde_json::json!({
            "auctionId": 7,
            "solutionId": solution_id,
            "submissionDeadlineSlot": 1_000_000,
        }))
        .send()
        .await
        .unwrap()
}

async fn post_solve(addr: SocketAddr, request: &serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/mock/solve"))
        .json(request)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn healthz_returns_200() {
    let addr = spawn_server(Vec::new()).await;
    let response = reqwest::Client::new()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn shuts_down_cleanly_on_signal() {
    let api = api_with(Vec::new(), Mocks::new()).await;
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

#[tokio::test]
async fn solve_returns_converted_solutions() {
    let engine = spawn_mock_solver_engine(serde_json::json!({
        "solutions": [{
            "id": 42,
            "prices": {
                (pubkey(0x33).to_string()): "2000",
                (pubkey(0x44).to_string()): "1000",
            },
            "trades": [{
                "orderUid": uid(),
                "executedAmount": "1000",
            }],
            "interactions": [],
        }]
    }))
    .await;
    let (solver, account) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/solve"))
        .json(&solve_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    // The sell order's side-matching amount fills `executedSell` and the
    // counterpart leg is derived from the clearing prices.
    let expected = serde_json::json!({
        "solutions": [{
            "solutionId": 42,
            "solver": account.to_string(),
            "orders": {
                (uid()): {
                    "executedSell": "1000",
                    "executedBuy": "2000",
                    "fee": "0",
                }
            }
        }]
    });
    assert_eq!(json, expected);
}

/// The default mock RPC answers every account lookup with "absent", so the
/// order's buy token account is flagged for creation on the way to the engine.
#[tokio::test]
async fn solve_flags_a_missing_buy_token_account_to_the_engine() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve(addr).await;
    assert_eq!(response_ids(&body), vec![1]);

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(
        request["orders"][0]["missingBuyTokenAccount"],
        serde_json::json!(true)
    );
}

#[tokio::test]
async fn solve_forwards_native_prices_to_the_engine() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;
    let mut request = solve_request();
    request["tokens"] =
        serde_json::json!({ (pubkey(0x33).to_string()): { "price": "1500000000" } });

    call_solve_with(addr, request).await;

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(
        request["tokens"],
        serde_json::json!({ (pubkey(0x33).to_string()): { "referencePrice": "1500000000" } })
    );
}

/// 400 of the order's 1000 already sold: the engine is asked for the 600
/// left, with the buy limit scaled to 1200 and the signed amounts alongside,
/// and a fill of the remainder comes back. A fill over the remainder is an
/// invalid engine response.
#[tokio::test]
async fn solve_sends_a_partially_filled_order_as_its_remainder() {
    let (uid, request) = partial_fill_request(OrderKind::Sell, "400");
    let engine_fill = |executed: &str| {
        serde_json::json!({ "solutions": [{
            "id": 1,
            "prices": {
                (pubkey(0x33).to_string()): "2000",
                (pubkey(0x44).to_string()): "1000",
            },
            "trades": [{ "orderUid": &uid, "executedAmount": executed }],
            "interactions": [],
        }]})
    };

    let (engine, requests) = spawn_recording_solver_engine(engine_fill("600")).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;
    let body = call_solve_with(addr, request.clone()).await;
    assert_eq!(response_ids(&body), vec![1]);
    assert_eq!(body["solutions"][0]["orders"][&uid]["executedSell"], "600");
    let sent = requests.lock().unwrap().take().unwrap();
    let sent = &sent["orders"][0];
    assert_eq!(sent["sellAmount"], "600");
    assert_eq!(sent["buyAmount"], "1200");
    assert_eq!(sent["amount"], "600");
    assert_eq!(sent["fullSellAmount"], "1000");
    assert_eq!(sent["fullBuyAmount"], "2000");
    assert_eq!(sent["partiallyFillable"], true);

    let (engine, _) = spawn_recording_solver_engine(engine_fill("601")).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;
    let response = post_solve(addr, &request).await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "SolverFailed");
}

/// A buy order with 1999 of its 2000 received has 1 left to buy, and its
/// 1000 sell limit scales to 0: the program only accepts a fill selling
/// nothing, so no engine can fill it. The driver drops it and, with nothing
/// left, never calls the engine.
#[tokio::test]
async fn solve_drops_an_order_with_nothing_left_to_fill() {
    let (_, request) = partial_fill_request(OrderKind::Buy, "1999");
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve_with(addr, request).await;
    assert!(response_ids(&body).is_empty());
    assert!(requests.lock().unwrap().is_none());
}

/// An absent buy token account that is not the owner's associated token
/// account is nothing the settlement can create, so the payout would revert:
/// the driver drops the order and, with nothing left to fill, never calls the
/// engine.
#[tokio::test]
async fn solve_drops_an_order_whose_buy_account_cannot_be_created() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;
    let mut request = solve_request();
    request["orders"][0]["buyTokenAccount"] = serde_json::json!(pubkey(0x66).to_string());

    let body = call_solve_with(addr, request).await;
    assert!(response_ids(&body).is_empty());
    assert!(requests.lock().unwrap().is_none());
}

/// With `receiver` naming the wallet the absent buy token account belongs to,
/// the settlement can create it: the order stays in and is flagged to the
/// engine like a missing account of the owner.
#[tokio::test]
async fn solve_flags_a_receivers_missing_buy_token_account_to_the_engine() {
    let receiver = Pubkey::find_program_address(&[b"vault"], &pubkey(0xcc)).0;
    let buy_token_account =
        associated_token_address(&receiver, &pubkey(0x44), TokenProgram::SplToken);
    let intent = OrderIntent {
        buy: Asset::TokenProgram(TokenAsset {
            mint: pubkey(0x44),
            token_account: buy_token_account,
        }),
        ..test_order_intent()
    };
    let uid = format!("0x{}", const_hex::encode(intent.uid().to_bytes()));
    let mut response = engine_response(&[(1, "2000")]);
    response["solutions"][0]["trades"][0]["orderUid"] = serde_json::json!(uid);
    let (engine, requests) = spawn_recording_solver_engine(response).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;
    let mut request = solve_request();
    let order = &mut request["orders"][0];
    order["uid"] = serde_json::json!(uid);
    order["orderPda"] =
        serde_json::json!(find_order_pda(&program_id(), &intent.uid()).0.to_string());
    order["receiver"] = serde_json::json!(receiver.to_string());
    order["buyTokenAccount"] = serde_json::json!(buy_token_account.to_string());

    let body = call_solve_with(addr, request).await;
    assert_eq!(response_ids(&body), vec![1]);
    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(
        request["orders"][0]["missingBuyTokenAccount"],
        serde_json::json!(true)
    );
}

/// Two solutions with the same id: the driver keeps only the last occurrence
/// (each `HashMap::insert` replaces the earlier entry), because
/// the id is the handle `/settle` addresses a solution by.
#[tokio::test]
async fn solve_discards_duplicate_solution_ids() {
    let solution = serde_json::json!({
        "id": 42,
        "prices": {
            (pubkey(0x33).to_string()): "2000",
            (pubkey(0x44).to_string()): "1000",
        },
        "trades": [{
            "orderUid": uid(),
            "executedAmount": "1000",
        }],
        "interactions": [],
    });
    let engine = spawn_mock_solver_engine(serde_json::json!({
        "solutions": [solution.clone(), solution],
    }))
    .await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/solve"))
        .json(&solve_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["solutions"].as_array().unwrap().len(), 1);
}

/// A solution whose settlement transaction is over the network's byte limit
/// is dropped at `/solve`: it would win the auction and then fail to settle.
#[tokio::test]
async fn solve_drops_a_solution_over_the_transaction_size_limit() {
    let solution = |id: u64, interactions: serde_json::Value| {
        serde_json::json!({
            "id": id,
            "prices": { (pubkey(0x33).to_string()): "2000", (pubkey(0x44).to_string()): "1000" },
            "trades": [{ "orderUid": uid(), "executedAmount": "1000" }],
            "interactions": interactions,
        })
    };
    let interaction = |zero_bytes: usize| {
        serde_json::json!([{
            "programId": pubkey(0x99).to_string(),
            "accounts": [],
            "instructionData": "AAAA".repeat(zero_bytes / 3),
        }])
    };
    // The v1 settlement takes 1,233 bytes of instruction data, past v0's
    // 1,232-byte limit, but nothing fits 4,097 bytes of it.
    let engine = spawn_mock_solver_engine(serde_json::json!({
        "solutions": [
            solution(1, serde_json::json!([])),
            solution(2, interaction(4_098)),
            solution(3, interaction(1_233)),
        ],
    }))
    .await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/solve"))
        .json(&solve_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response_ids(&response.json().await.unwrap()), [1, 3]);
}

#[tokio::test]
async fn solve_with_engine_down_returns_solver_failed() {
    // Point the solver at a port with no listener.
    let (dead, _) = dead_solver().await;
    let addr = spawn_server(vec![dead]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/solve"))
        .json(&solve_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "SolverFailed");
}

#[tokio::test]
async fn settle_rejects_non_positive_auction_id() {
    let (dead, _) = dead_solver().await;
    let addr = spawn_server(vec![dead]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/settle"))
        .json(
            &serde_json::json!({ "auctionId": 0, "solutionId": 3, "submissionDeadlineSlot": 125 }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "InvalidAuctionId");
}

#[tokio::test]
async fn settle_rejects_a_passed_submission_deadline() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;

    // The mock RPC reports slot 1000, so a deadline of 500 is already past.
    let mut mocks = Mocks::new();
    mocks.insert(RpcRequest::GetSlot, serde_json::json!(1000));

    let api = Api {
        addr: "0.0.0.0:0".parse().unwrap(),
        blockchain: blockchain_with(mocks).await,
        solvers: vec![solver],
        priority_fee: priority_fee(),
        bundles: None,
    };
    let (listener, addr) = api.bind().await.unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(async move { api.serve(listener, shutdown).await.unwrap() });

    // Populate the cache with a solution for auction 7.
    let body = call_solve(addr).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/settle"))
        .json(&serde_json::json!({
            "auctionId": 7,
            "solutionId": solution_id,
            "submissionDeadlineSlot": 500,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "DeadlineExceeded");
}

/// The RPC reports a 10_000 micro-lamport fee and the engine sends no compute
/// unit estimate, so the fee is computed at the runtime's default for the two
/// settlement instructions, 400k units: 4_000 lamports, one over the budget.
#[tokio::test]
async fn settle_refuses_a_priority_fee_over_budget() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    let addr = spawn_server_with_policy(
        vec![solver],
        mocks,
        PriorityFeePolicy {
            max_priority_fee_lamports: 3_999,
            ..priority_fee()
        },
    )
    .await;

    let body = call_solve(addr).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();

    let response = call_settle(addr, solution_id).await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "PriorityFeeTooHigh");
}

/// Same fee as above, but the `/solve` simulation reports the settlement's
/// compute units, so the fee is priced at those plus the 10% headroom and
/// the 20_000 fixed units, 130_000 units: 1_300 lamports, exactly the
/// budget, so the settle reaches the send. A unit more is over it.
#[tokio::test]
async fn settle_prices_the_priority_fee_at_the_simulated_compute_units() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = simulation_mocks(100_000);
    // A signature other than the transaction's own fails the send.
    mocks.insert(
        RpcRequest::SendTransaction,
        serde_json::json!(Signature::default().to_string()),
    );
    let addr = spawn_server_with_policy(
        vec![solver],
        mocks,
        PriorityFeePolicy {
            max_priority_fee_lamports: 1_300,
            ..priority_fee()
        },
    )
    .await;

    let body = call_solve(addr).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();

    let response = call_settle(addr, solution_id).await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "FailedToSubmit");
}

/// The mock RPC answers no bundle simulation, so the driver prices the cut
/// at the policy's 200_000 default units: 2_000 lamports, within the 3_999
/// budget. The settlement declares the same 200_000, not the runtime's
/// default of 200_000 per instruction that the budget refuses, so the settle
/// reaches the send.
#[tokio::test]
async fn settle_declares_the_compute_units_an_unsimulated_cut_was_priced_at() {
    let engine = spawn_mock_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    // A signature other than the transaction's own fails the send.
    mocks.insert(
        RpcRequest::SendTransaction,
        serde_json::json!(Signature::default().to_string()),
    );
    let addr = spawn_server_with_policy(
        vec![solver],
        mocks,
        PriorityFeePolicy {
            max_priority_fee_lamports: 3_999,
            default_compute_unit_limit: 200_000,
            ..priority_fee()
        },
    )
    .await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(1_000)).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();

    let response = call_settle(addr, solution_id).await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "FailedToSubmit");
}

#[tokio::test]
async fn solve_keeps_the_first_of_duplicate_solution_ids() {
    // Both solutions use id 7 but different sell prices. `executedBuy`
    // identifies the survivor: 1000 * 2000 / 1000 = 2000 for the first one.
    let engine = spawn_mock_solver_engine(engine_response(&[(7, "2000"), (7, "4000")])).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve(addr).await;
    let expected = serde_json::json!({
        "solutions": [{
            "solutionId": 7,
            "solver": account.to_string(),
            "orders": {
                (uid()): {
                    "executedSell": "1000",
                    "executedBuy": "2000",
                    "fee": "0",
                }
            }
        }]
    });
    assert_eq!(body, expected);
}

#[tokio::test]
async fn solve_preserves_the_solvers_ordering() {
    let engine =
        spawn_mock_solver_engine(engine_response(&[(3, "2000"), (1, "2000"), (2, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve(addr).await;
    assert_eq!(response_ids(&body), vec![3, 1, 2]);
}

/// A `/quote` request body for the given side.
fn quote_request(kind: &str, amount: &str) -> serde_json::Value {
    let deadline = chrono::Utc::now() + chrono::Duration::minutes(5);
    serde_json::json!({
        "sellToken": pubkey(0x33).to_string(),
        "buyToken": pubkey(0x44).to_string(),
        "amount": amount,
        "kind": kind,
        "deadline": deadline.to_rfc3339(),
    })
}

/// A canned engine solution for the fabricated quote order, whose uid is
/// zero.
fn quote_solution(executed_amount: &str) -> serde_json::Value {
    serde_json::json!({
        "solutions": [{
            "id": 42,
            "prices": {
                (pubkey(0x33).to_string()): "2000",
                (pubkey(0x44).to_string()): "1000",
            },
            "trades": [{
                "orderUid": format!("0x{}", "00".repeat(32)),
                "executedAmount": executed_amount,
            }],
            "interactions": [],
        }]
    })
}

/// The mock RPC reports 10_000 micro-lamports per unit and the engine sends
/// no compute estimate, so every quote here pays the 1.4M unit ceiling's
/// 14_000 lamports plus the 5_000 signature fee.
#[tokio::test]
async fn quote_returns_the_executed_amounts() {
    let engine = spawn_mock_solver_engine(quote_solution("1000")).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "sellAmount": "1000",
            "buyAmount": "2000",
            "solver": account.to_string(),
            "networkFee": "19000",
        })
    );
}

#[tokio::test]
async fn buy_quote_returns_the_executed_amounts() {
    let engine = spawn_mock_solver_engine(quote_solution("2000")).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("buy", "2000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "sellAmount": "1000",
            "buyAmount": "2000",
            "solver": account.to_string(),
            "networkFee": "19000",
        })
    );
}

/// The lamports settling the standard solve request costs a driver that
/// charges them: the rent of the order's missing 165-byte buy token account
/// at the SDK's default rent, the mock RPC answering no rent sysvar, plus the
/// 19_000 lamport network fee of the 1.4M unit ceiling at the mock's 10_000
/// micro-lamports per unit.
fn execution_cost() -> u64 {
    Rent::default().minimum_balance(spl_token_interface::state::Account::LEN) + 19_000
}

/// The standard solve request pricing the buy token so that the execution
/// cost at the ceiling comes to exactly `atoms` of its atoms.
fn solve_request_priced_for_a_cut_of(atoms: u64) -> serde_json::Value {
    let mut request = solve_request();
    let price = execution_cost() * 1_000_000_000 / atoms;
    request["tokens"] =
        serde_json::json!({ (pubkey(0x44).to_string()): { "price": price.to_string() } });
    request
}

/// The auction order sells 1000 for at least 2000. The cut is 100 atoms and
/// the fee 500 bps, so the engine is asked for 2211, the 2100 moved limit
/// tightened by the fee, with no account flagged, and its route paying 3000
/// is reported at 2750: 3000 less the 150 fee and the cut, which add up to
/// the reported fee.
#[tokio::test]
async fn solve_cuts_the_execution_cost_and_the_fee_from_the_fill() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 500).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(100)).await;
    let amounts = &body["solutions"][0]["orders"][uid()];
    assert_eq!(amounts["executedSell"], "1000");
    assert_eq!(amounts["executedBuy"], "2750");
    assert_eq!(amounts["fee"], "250");

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(request["orders"][0]["buyAmount"], "2211");
    assert!(request["orders"][0].get("missingBuyTokenAccount").is_none());
}

/// The mock RPC answers no bundle simulation, so the units come from the
/// policy's 200_000 default: 2_000 lamports of priority fee instead of the
/// ceiling's 14_000, so the rent and fee priced at 1000 atoms for the ceiling
/// come to 995. The limit sent to the engine moves by the same 995.
#[tokio::test]
async fn solve_cuts_at_the_policy_default_compute_units_without_a_simulation() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let addr = spawn_server_with_policy(
        vec![solver],
        Mocks::new(),
        PriorityFeePolicy {
            default_compute_unit_limit: 200_000,
            ..priority_fee()
        },
    )
    .await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(1_000)).await;
    assert_eq!(body["solutions"][0]["orders"][uid()]["executedBuy"], "2005");

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(request["orders"][0]["buyAmount"], "2995");
}

/// With bundles on, the cut and the moved limit include the tip. The 12_000
/// lamport tip plus 2_000 lamports of priority fee at the policy's 200_000
/// default units equals the ceiling's 14_000, so both come to exactly the 1000
/// atoms the request is priced at.
#[tokio::test]
async fn solve_cuts_the_bundle_tip_from_the_fill() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let addr = spawn_api(Api {
        priority_fee: PriorityFeePolicy {
            default_compute_unit_limit: 200_000,
            ..priority_fee()
        },
        bundles: Some(bundles(12_000)),
        ..api_with(vec![solver], Mocks::new()).await
    })
    .await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(1_000)).await;
    assert_eq!(body["solutions"][0]["orders"][uid()]["executedBuy"], "2000");

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(request["orders"][0]["buyAmount"], "3000");
}

/// The simulation reports 100_000 units, so the settlement declares 130_000
/// and the cut is priced at them: 1_300 lamports of priority fee, 994 atoms.
/// The limit sent to the engine still moves by the 1000 of the policy's
/// default, the ceiling here, since no route exists yet.
#[tokio::test]
async fn solve_cuts_at_the_simulated_compute_units() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let mocks = simulation_mocks(100_000);
    let addr = spawn_server_with_mocks(vec![solver], mocks).await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(1_000)).await;
    assert_eq!(body["solutions"][0]["orders"][uid()]["executedBuy"], "2006");

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(request["orders"][0]["buyAmount"], "3000");
}

/// The settlement declares the simulated units plus the headroom and the cut
/// is priced at it, whatever the engine estimated. 100_000 simulated units
/// declare 130_000: 1_300 lamports at the mock's 10_000 micro-lamports, kept
/// at a 1_300 budget and dropped at 1_299 under an engine's 50_000, and kept
/// at 1_300 under an engine's 200_000 too.
#[tokio::test]
async fn solve_declares_the_simulated_units_whatever_the_engine_estimated() {
    async fn solve_ids(cu_estimate: u32, max_priority_fee_lamports: u64) -> Vec<u64> {
        let mut response = engine_response(&[(1, "3000")]);
        response["solutions"][0]["cuEstimate"] = serde_json::json!(cu_estimate);
        let engine = spawn_mock_solver_engine(response).await;
        let (solver, _) = solver_with_fee(engine, 0).await;
        let mocks = simulation_mocks(100_000);
        let addr = spawn_server_with_policy(
            vec![solver],
            mocks,
            PriorityFeePolicy {
                max_priority_fee_lamports,
                ..priority_fee()
            },
        )
        .await;

        let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(100)).await;
        response_ids(&body)
    }

    assert_eq!(solve_ids(50_000, 1_300).await, vec![1]);
    assert!(solve_ids(50_000, 1_299).await.is_empty());
    assert_eq!(solve_ids(200_000, 1_300).await, vec![1]);
}

/// The reserve fetch before the engine is asked takes the one queued fee
/// answer. Of the two solutions' own fetches, one gets the `null` and fails,
/// the other the mock's default. The failed one's cut is priced at the
/// reserve's cluster-wide fees instead, same 10_000 micro-lamports here, so
/// both solutions come back, cut the same way.
#[tokio::test]
async fn solve_prices_the_cut_at_the_reserve_fees_when_the_fee_fetch_fails() {
    let engine = spawn_mock_solver_engine(engine_response(&[(1, "3000"), (2, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let mocks = MocksMap::from_iter([
        (
            RpcRequest::GetRecentPrioritizationFees,
            serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
        ),
        (
            RpcRequest::GetRecentPrioritizationFees,
            serde_json::Value::Null,
        ),
    ]);
    let addr = spawn_server_with_mocks(vec![solver], mocks).await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(100)).await;
    assert_eq!(response_ids(&body), vec![1, 2]);
    assert_eq!(body["solutions"][0]["orders"][uid()]["executedBuy"], "2900");
    assert_eq!(body["solutions"][1]["orders"][uid()]["executedBuy"], "2900");
}

/// A route paying exactly the 2000 limit undercuts it once the cut applies
/// and is dropped before the autopilot sees it. The other solution survives.
#[tokio::test]
async fn solve_drops_the_fill_the_cut_pushes_under_the_limit() {
    let engine = spawn_mock_solver_engine(engine_response(&[(1, "2000"), (2, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve_with(addr, solve_request_priced_for_a_cut_of(100)).await;
    assert_eq!(response_ids(&body), vec![2]);
}

/// Without a price for its buy token the order cannot be cut, so the engine
/// is not asked at all.
#[tokio::test]
async fn solve_does_not_send_an_unpriced_order_it_would_cut() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 0).await;
    let addr = spawn_server(vec![solver]).await;

    let body = call_solve(addr).await;
    assert!(response_ids(&body).is_empty());
    assert!(requests.lock().unwrap().is_none());
}

/// The standard solve request with `policies` on its order.
fn solve_request_with_policies(
    mut request: serde_json::Value,
    policies: serde_json::Value,
) -> serde_json::Value {
    request["orders"][0]["protocolFees"] = policies;
    request
}

/// The auction order sells 1000 for at least 2000, the cut is 100 atoms, the
/// solver fee 500 bps and the protocol fee 10 bps of the volume. The engine
/// is asked for 2213: 2002 is the least leg the protocol fee leaves at 2000,
/// the cut moves it to 2102 and the solver fee tightens that. Its route
/// paying 3000 is reported at 2748: 3000 less the 150 solver fee, the cut,
/// and the 2 protocol fee of what is left, which add up to the reported fee.
/// The engine sees no policy.
#[tokio::test]
async fn solve_takes_the_protocol_fee_after_the_cut_and_the_solver_fee() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_fee(engine, 500).await;
    let addr = spawn_server(vec![solver]).await;

    let request = solve_request_with_policies(
        solve_request_priced_for_a_cut_of(100),
        serde_json::json!([{"volume": {"factor": 0.001}}]),
    );
    let body = call_solve_with(addr, request).await;
    let amounts = &body["solutions"][0]["orders"][uid()];
    assert_eq!(amounts["executedSell"], "1000");
    assert_eq!(amounts["executedBuy"], "2748");
    assert_eq!(amounts["fee"], "252");

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(request["orders"][0]["buyAmount"], "2213");
    assert!(request["orders"][0].get("protocolFees").is_none());
}

/// An engine pricing its own costs still has the protocol fee taken: half
/// the 1000 surplus over the 2000 limit, capped at 1% of the 3000 bought. A
/// surplus policy leaves the engine's limit alone.
#[tokio::test]
async fn solve_takes_the_protocol_fee_from_a_self_pricing_engines_fill() {
    let (engine, requests) = spawn_recording_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let request = solve_request_with_policies(
        solve_request(),
        serde_json::json!([{"surplus": {"factor": 0.5, "maxVolumeFactor": 0.01}}]),
    );
    let body = call_solve_with(addr, request).await;
    assert_eq!(body["solutions"][0]["orders"][uid()]["executedBuy"], "2970");

    let request = requests.lock().unwrap().take().unwrap();
    assert_eq!(request["orders"][0]["buyAmount"], "2000");
}

#[tokio::test]
async fn solve_rejects_a_fee_policy_factor_outside_the_unit_interval() {
    let engine = spawn_mock_solver_engine(engine_response(&[(1, "3000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let request = solve_request_with_policies(
        solve_request(),
        serde_json::json!([{"volume": {"factor": 1.0}}]),
    );
    let response = post_solve(addr, &request).await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["kind"], "InvalidFeePolicy");
}

/// A quote shrinks by the fee like a fill, but not by the execution costs:
/// the orderbook nets those from the quote itself, so the engine's 2000 buy
/// comes back as 1900 with the network fee beside it.
#[tokio::test]
async fn sell_quote_reports_the_fee_adjusted_buy_amount() {
    let engine = spawn_mock_solver_engine(quote_solution("1000")).await;
    let (solver, account) = solver_with_fee(engine, 500).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "sellAmount": "1000",
            "buyAmount": "1900",
            "solver": account.to_string(),
            "networkFee": "19000",
        })
    );
}

/// A buy quote pulls `1000 * 1.05 = 1050` sell units after a 500 bps fee; the
/// quote order's unbounded sell limit does not overflow the check.
#[tokio::test]
async fn buy_quote_reports_the_fee_adjusted_sell_amount() {
    let engine = spawn_mock_solver_engine(quote_solution("2000")).await;
    let (solver, account) = solver_with_fee(engine, 500).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("buy", "2000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "sellAmount": "1050",
            "buyAmount": "2000",
            "solver": account.to_string(),
            "networkFee": "19000",
        })
    );
}

#[tokio::test]
async fn quote_with_identical_tokens_is_rejected() {
    // Validation short-circuits before the engine is called.
    let (solver, _) = dead_solver().await;
    let addr = spawn_server(vec![solver]).await;

    let mut body = quote_request("sell", "1000");
    body["buyToken"] = serde_json::json!(pubkey(0x33).to_string());
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "QuoteSameTokens");
}

#[tokio::test]
async fn quote_selling_wsol_for_native_sol_is_rejected() {
    let (solver, _) = dead_solver().await;
    let addr = spawn_server(vec![solver]).await;

    let mut body = quote_request("sell", "1000");
    body["sellToken"] = serde_json::json!(native_mint::ID.to_string());
    body["buyToken"] = serde_json::json!(ENCODED_NATIVE_SOL_TRANSFER.to_string());
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "QuoteSameTokens");
}

/// The engine sees a native SOL buy as a wSOL buy, so it keys the buy price
/// by the wSOL mint.
#[tokio::test]
async fn native_sol_buy_quote_is_priced_as_wsol() {
    let mut solution = quote_solution("1000");
    let prices = solution["solutions"][0]["prices"].as_object_mut().unwrap();
    let buy_price = prices.remove(&pubkey(0x44).to_string()).unwrap();
    prices.insert(native_mint::ID.to_string(), buy_price);
    let engine = spawn_mock_solver_engine(solution).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let mut body = quote_request("sell", "1000");
    body["buyToken"] = serde_json::json!(ENCODED_NATIVE_SOL_TRANSFER.to_string());
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "sellAmount": "1000",
            "buyAmount": "2000",
            "solver": account.to_string(),
            "networkFee": "19000",
        })
    );
}

#[tokio::test]
async fn quote_without_a_solution_is_quoting_failed() {
    // An engine that routes nothing answers with an empty solution list.
    let engine = spawn_mock_solver_engine(serde_json::json!({"solutions": []})).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "QuotingFailed");
}

/// The fee follows the engine's compute unit estimate: 10_000 micro-lamports
/// over 200_000 units is 2_000 lamports, plus the 5_000 lamport signature fee.
#[tokio::test]
async fn quote_prices_the_network_fee_at_the_engines_compute_estimate() {
    let mut solution = quote_solution("1000");
    solution["solutions"][0]["cuEstimate"] = serde_json::json!(200_000);
    let engine = spawn_mock_solver_engine(solution).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    let addr = spawn_server_with_mocks(vec![solver], mocks).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["networkFee"], "7000");
}

/// Without an estimate from the engine the fee follows the policy's 200_000
/// unit default: 2_000 lamports plus the 5_000 signature fee.
#[tokio::test]
async fn quote_without_an_engine_estimate_is_priced_at_the_policy_default() {
    let engine = spawn_mock_solver_engine(quote_solution("1000")).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    let addr = spawn_server_with_policy(
        vec![solver],
        mocks,
        PriorityFeePolicy {
            default_compute_unit_limit: 200_000,
            ..priority_fee()
        },
    )
    .await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["networkFee"], "7000");
}

/// A route the driver would refuse to settle over the priority fee budget is
/// not quoted either: at the mock RPC's 10_000 micro-lamports and the 1.4M
/// unit ceiling the fee is 14_000 lamports, one over the budget.
#[tokio::test]
async fn quote_refuses_a_priority_fee_over_budget() {
    let engine = spawn_mock_solver_engine(quote_solution("1000")).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server_with_policy(
        vec![solver],
        Mocks::new(),
        PriorityFeePolicy {
            max_priority_fee_lamports: 13_999,
            ..priority_fee()
        },
    )
    .await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "PriorityFeeTooHigh");
}

/// A quoted solution must not become settleable: quoting leaves the solution
/// cache untouched, so any later `/settle` misses.
#[tokio::test]
async fn quoting_does_not_populate_the_settle_cache() {
    let engine = spawn_mock_solver_engine(quote_solution("1000")).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{addr}/mock/quote"))
        .json(&quote_request("sell", "1000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let response = client
        .post(format!("http://{addr}/mock/settle"))
        .json(&serde_json::json!({
            "auctionId": 1,
            "solutionId": 42,
            "submissionDeadlineSlot": 100,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "SolutionNotAvailable");
}

/// A throttled solver takes part in one solve out of every N, counting the
/// solves it receives rather than the auction id. Off the stride the driver
/// answers an empty solution set without asking the engine, on the stride the
/// request reaches the (dead) engine and fails.
#[tokio::test]
async fn solve_takes_part_every_nth_solve() {
    let addr = spawn_server(vec![throttled_dead_solver(2).await]).await;

    // First solve (seq 0) takes part: it reaches the dead engine and fails.
    assert_eq!(solve_status(addr).await, reqwest::StatusCode::BAD_REQUEST);

    // Second solve (seq 1) sits out with an empty solution set.
    let body = call_solve(addr).await;
    assert_eq!(body["solutions"].as_array().unwrap().len(), 0);

    // Third solve (seq 2) takes part again, one full stride later.
    assert_eq!(solve_status(addr).await, reqwest::StatusCode::BAD_REQUEST);
}

/// The other solve tests run against a mock that cannot simulate a bundle
/// and keep their solutions: only a failing simulation drops one.
#[tokio::test]
async fn solve_drops_a_solution_whose_bundle_simulation_fails() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        SIMULATE_BUNDLE,
        serde_json::json!({
            "context": { "slot": 1 },
            "value": { "transactionResults": [
                { "err": null, "logs": [] },
                { "err": { "InstructionError": [1, { "Custom": 1 }] }, "logs": ["boom"] },
            ] },
        }),
    );
    let addr = spawn_server_with_mocks(vec![solver], mocks).await;

    let body = call_solve_with(addr, sponsored_solve_request()).await;
    assert_eq!(response_ids(&body), Vec::<u64>::new());
}

#[tokio::test]
async fn solve_rejects_a_malformed_creation() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;

    let mut request = solve_request();
    request["orders"][0]["creation"] = "AQID".into();
    let response = post_solve(addr, &request).await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "InvalidCreation");
}

/// A bundle answer covering fewer transactions than sent, with no failure
/// named, is no verdict: the solution stays in the race.
#[tokio::test]
async fn solve_keeps_a_solution_whose_bundle_simulation_stops_short() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        SIMULATE_BUNDLE,
        serde_json::json!({
            "context": { "slot": 1 },
            "value": { "transactionResults": [] },
        }),
    );
    let addr = spawn_server_with_mocks(vec![solver], mocks).await;

    let body = call_solve_with(addr, sponsored_solve_request()).await;
    assert_eq!(response_ids(&body), vec![42]);
}

/// A request naming an owner is answered with the settlement of that owner's
/// order of the executed amounts: the solver is its only signer and it
/// names the order's PDA and sell token account.
#[tokio::test]
async fn quote_with_an_owner_answers_the_settlement_transaction() {
    let engine = spawn_mock_solver_engine(quote_solution("1000")).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let addr = spawn_server(vec![solver]).await;
    let owner = pubkey(0x66);
    let mut request = quote_request("sell", "1000");
    request["owner"] = serde_json::json!(owner.to_string());

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["buyAmount"], "2000");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(json["transaction"].as_str().unwrap())
        .unwrap();
    let transaction: VersionedTransaction = wincode::deserialize(&bytes).unwrap();
    let keys = transaction.message.static_account_keys();
    assert_eq!(transaction.message.header().num_required_signatures, 1);
    assert_eq!(keys[0], account);
    let order = QuoteOrder {
        owner,
        sell_mint: pubkey(0x33),
        sell_program: TokenProgram::SplToken,
        buy_mint: pubkey(0x44),
        buy_program: Some(TokenProgram::SplToken),
        sell_amount: 1_000,
        buy_amount: 2_000,
        kind: OrderKind::Sell,
    };
    let pda = find_order_pda(&program_id(), &order.intent().unwrap().uid()).0;
    assert!(keys.contains(&pda));
    assert!(keys.contains(&order.sell_token_account()));
}

/// The settlement declares the compute unit ceiling over the engine's
/// estimate, while the network fee stays priced at the estimate: 2_000
/// lamports plus the 5_000 signature fee.
#[tokio::test]
async fn quote_settlement_declares_the_compute_unit_ceiling() {
    let mut solution = quote_solution("1000");
    solution["solutions"][0]["cuEstimate"] = serde_json::json!(200_000);
    let engine = spawn_mock_solver_engine(solution).await;
    let (solver, _) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    let addr = spawn_server_with_mocks(vec![solver], mocks).await;
    let mut request = quote_request("sell", "1000");
    request["owner"] = serde_json::json!(pubkey(0x66).to_string());

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["networkFee"], "7000");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(json["transaction"].as_str().unwrap())
        .unwrap();
    let transaction: VersionedTransaction = wincode::deserialize(&bytes).unwrap();
    let VersionedMessage::V1(message) = transaction.message else {
        panic!("quote settlements are v1 messages");
    };
    assert_eq!(message.config.compute_unit_limit, Some(1_400_000));
}

/// With bundles on, the quote's network fee adds the 1_000 lamport tip to the
/// 7_000 lamports the settlement costs without it, and the quoted settlement
/// pays the tip.
#[tokio::test]
async fn quote_prices_the_bundle_tip_its_settlement_pays() {
    let mut solution = quote_solution("1000");
    solution["solutions"][0]["cuEstimate"] = serde_json::json!(200_000);
    let engine = spawn_mock_solver_engine(solution).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let mut mocks = Mocks::new();
    mocks.insert(
        RpcRequest::GetRecentPrioritizationFees,
        serde_json::json!([{ "slot": 1, "prioritizationFee": 10_000 }]),
    );
    let addr = spawn_api(Api {
        bundles: Some(bundles(1_000)),
        ..api_with(vec![solver], mocks).await
    })
    .await;
    let mut request = quote_request("sell", "1000");
    request["owner"] = serde_json::json!(pubkey(0x66).to_string());

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/quote"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["networkFee"], "8000");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(json["transaction"].as_str().unwrap())
        .unwrap();
    assert_tips(&wincode::deserialize(&bytes).unwrap(), account, 1_000);
}

/// With bundles on, the creation the cluster doesn't know and the settlement go
/// to the bundle endpoint as one bundle, with the API key, and the settlement
/// pays the tip. The node rejects every send, so the signature the driver
/// returns can only come from the bundle.
#[tokio::test]
async fn settle_sends_the_creation_and_the_tipping_settlement_as_one_bundle() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let (endpoint, requests) = spawn_bundle_endpoint().await;
    let endpoint = SolanaRPC::new_with_api_key(
        &endpoint,
        Duration::from_secs(10),
        CommitmentConfig::confirmed(),
        "bundle",
        "secret",
    )
    .unwrap();
    let creation = VersionedTransaction {
        signatures: vec![Signature::from([9; 64])],
        message: Default::default(),
    };
    let passed = serde_json::json!({ "err": null, "logs": [], "unitsConsumed": 100_000 });
    let simulation = serde_json::json!({
        "context": { "slot": 1 },
        "value": { "transactionResults": [passed, passed] },
    });
    let mocks = MocksMap::from_iter([
        // One for `/solve` and one for `/settle`.
        (SIMULATE_BUNDLE, simulation.clone()),
        (SIMULATE_BUNDLE, simulation),
        (
            RpcRequest::GetSignatureStatuses,
            serde_json::json!({ "context": { "slot": 1 }, "value": [null] }),
        ),
        (
            RpcRequest::SendTransaction,
            serde_json::json!(Signature::default().to_string()),
        ),
    ]);
    let addr = spawn_api(Api {
        addr: "0.0.0.0:0".parse().unwrap(),
        blockchain: blockchain_with_bundle_endpoints(mocks, vec![endpoint]).await,
        solvers: vec![solver],
        priority_fee: priority_fee(),
        bundles: Some(bundles(1_000)),
    })
    .await;

    let body = call_solve_with(addr, sponsored_solve_request()).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();
    let encoded = |transaction: &VersionedTransaction| {
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(transaction).unwrap())
    };
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mock/settle"))
        .json(&serde_json::json!({
            "auctionId": 7,
            "solutionId": solution_id,
            "submissionDeadlineSlot": 1_000_000,
            "creations": [encoded(&creation)],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();

    let requests = requests.lock().unwrap();
    let (api_key, request) = &requests[0];
    assert_eq!(api_key, "secret");
    assert_eq!(request["method"], "sendBundle");
    assert_eq!(
        request["params"][1],
        serde_json::json!({ "encoding": "base64" })
    );
    let bundle: Vec<VersionedTransaction> = request["params"][0]
        .as_array()
        .unwrap()
        .iter()
        .map(|transaction| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(transaction.as_str().unwrap())
                .unwrap();
            wincode::deserialize(&bytes).unwrap()
        })
        .collect();
    let [bundled_creation, settlement] = &bundle[..] else {
        panic!("expected the creation and the settlement");
    };
    assert_eq!(bundled_creation, &creation);
    assert_tips(settlement, account, 1_000);
    assert_eq!(json["txSignature"], settlement.signatures[0].to_string());
}

/// With bundles on, a settlement that locks a vote account goes to the bundle
/// endpoint through `sendTransaction` instead of `sendBundle`, and pays the
/// tip. The node rejects every send, so the signature the driver returns can
/// only come from the endpoint.
#[tokio::test]
async fn settle_sends_a_settlement_that_locks_a_vote_account_through_send_transaction() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let (endpoint, requests) = spawn_bundle_endpoint().await;
    let endpoint = SolanaRPC::new_with_api_key(
        &endpoint,
        Duration::from_secs(10),
        CommitmentConfig::confirmed(),
        "bundle",
        "secret",
    )
    .unwrap();
    let vote_account = account_json(&Account {
        owner: "Vote111111111111111111111111111111111111111"
            .parse()
            .unwrap(),
        ..Account::default()
    });
    let absent = || multiple_accounts_json([]);
    let mut mocks = MocksMap::from(simulation_mocks(100_000));
    // `/solve` looks accounts up twice and `/settle` once, then `/settle`
    // asks for the owners of the settlement's accounts.
    for accounts in [
        absent(),
        absent(),
        absent(),
        multiple_accounts_json([vote_account]),
    ] {
        mocks.insert(RpcRequest::GetMultipleAccounts, accounts);
    }
    // A signature other than the transaction's own fails the send.
    mocks.insert(
        RpcRequest::SendTransaction,
        serde_json::json!(Signature::default().to_string()),
    );
    let addr = spawn_api(Api {
        addr: "0.0.0.0:0".parse().unwrap(),
        blockchain: blockchain_with_bundle_endpoints(mocks, vec![endpoint]).await,
        solvers: vec![solver],
        priority_fee: priority_fee(),
        bundles: Some(bundles(1_000)),
    })
    .await;

    let body = call_solve(addr).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();
    let response = call_settle(addr, solution_id).await;

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();

    let requests = requests.lock().unwrap();
    let [(api_key, request)] = &requests[..] else {
        panic!("expected one request");
    };
    assert_eq!(api_key, "secret");
    assert_eq!(request["method"], "sendTransaction");
    let settlement = decoded(&request["params"][0]);
    assert_tips(&settlement, account, 1_000);
    assert_eq!(json["txSignature"], settlement.signatures[0].to_string());
}

/// With bundles on, a settlement that locks a vote account lands its creation
/// through the node before it is simulated, as with bundles off. The node
/// rejects the creation at the first settle, which fails with
/// `FailedToCreate` and leaves the solution in the cache. At the second
/// settle the node takes the creation, and the bundle endpoint gets only the
/// settlement, through `sendTransaction`.
#[tokio::test]
async fn settle_lands_the_creation_of_a_vote_account_settlement_through_the_node() {
    let engine = spawn_mock_solver_engine(engine_response(&[(42, "2000")])).await;
    let (solver, account) = solver_with_keypair(engine).await;
    let (endpoint, requests) = spawn_bundle_endpoint().await;
    let endpoint = SolanaRPC::new_with_api_key(
        &endpoint,
        Duration::from_secs(10),
        CommitmentConfig::confirmed(),
        "bundle",
        "secret",
    )
    .unwrap();
    let creation = VersionedTransaction {
        signatures: vec![Signature::from([9; 64])],
        message: Default::default(),
    };
    let passed = serde_json::json!({ "err": null, "logs": [], "unitsConsumed": 100_000 });
    let absent = || (RpcRequest::GetMultipleAccounts, multiple_accounts_json([]));
    let vote_account = || {
        let account = account_json(&Account {
            owner: "Vote111111111111111111111111111111111111111"
                .parse()
                .unwrap(),
            ..Account::default()
        });
        (
            RpcRequest::GetMultipleAccounts,
            multiple_accounts_json([account]),
        )
    };
    let unknown = || {
        (
            RpcRequest::GetSignatureStatuses,
            serde_json::json!({ "context": { "slot": 1 }, "value": [null] }),
        )
    };
    let mocks = MocksMap::from_iter([
        // Only `/solve` simulates a bundle.
        (
            SIMULATE_BUNDLE,
            serde_json::json!({
                "context": { "slot": 1 },
                "value": { "transactionResults": [passed, passed] },
            }),
        ),
        // `/solve` looks accounts up three times.
        absent(),
        absent(),
        absent(),
        // Each `/settle` looks them up once, then asks for the owners of the
        // settlement's accounts.
        absent(),
        vote_account(),
        absent(),
        vote_account(),
        // The cluster doesn't know the creation: at the start of each settle,
        // and after the first one's rejected send.
        unknown(),
        unknown(),
        unknown(),
        // The node rejects the creation once, then takes it. A signature other
        // than the transaction's own fails the send.
        (
            RpcRequest::SendTransaction,
            serde_json::json!(Signature::default().to_string()),
        ),
        (
            RpcRequest::SendTransaction,
            serde_json::json!(creation.signatures[0].to_string()),
        ),
    ]);
    let addr = spawn_api(Api {
        addr: "0.0.0.0:0".parse().unwrap(),
        blockchain: blockchain_with_bundle_endpoints(mocks, vec![endpoint]).await,
        solvers: vec![solver],
        priority_fee: priority_fee(),
        bundles: Some(bundles(1_000)),
    })
    .await;

    let body = call_solve_with(addr, sponsored_solve_request()).await;
    let solution_id = body["solutions"][0]["solutionId"].as_u64().unwrap();
    let settle = || {
        reqwest::Client::new()
            .post(format!("http://{addr}/mock/settle"))
            .json(&serde_json::json!({
                "auctionId": 7,
                "solutionId": solution_id,
                "submissionDeadlineSlot": 1_000_000,
                "creations": [base64::engine::general_purpose::STANDARD
                    .encode(wincode::serialize(&creation).unwrap())],
            }))
            .send()
    };

    let response = settle().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["kind"], "FailedToCreate");

    assert_eq!(settle().await.unwrap().status(), reqwest::StatusCode::OK);
    let requests = requests.lock().unwrap();
    let [(_, request)] = &requests[..] else {
        panic!("expected one request");
    };
    assert_eq!(request["method"], "sendTransaction");
    assert_tips(&decoded(&request["params"][0]), account, 1_000);
}
