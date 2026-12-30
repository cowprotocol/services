//! The BE-184 checkpoint: one full auction cycle through [`AuctionLoop`]
//! against the real database and a mocked driver.

use {
    crate::{
        domain::{
            arbitrator::SolanaArbitrator,
            auction::Auction,
            cycle::SolanaCycle,
            fee::ProtocolFees,
            penalty_cap::PenaltyCapCalculator,
        },
        infra::{
            competition::DriverCompetition,
            driver::{Driver, dto},
            executor::DriverExecutor,
            observation::SettlementWindows,
            observer::CompetitionObserver,
            prices::NativePrices,
            provider::{BannedUsers, DbAuctionProvider},
        },
        run::Liveness,
        run_loop::{
            AuctionLoop,
            AuctionProvider,
            CycleTrigger,
            NextAuction,
            Probes,
            RankingInfo,
            SolverCompetition,
            WinnerSelection,
        },
    },
    async_trait::async_trait,
    axum::{Json, Router, extract::State, routing::post},
    chain_types::solana::{IntentHash, Pubkey, Signature},
    cow_solana_rpc::{Mocks, RpcRequest, SolanaRPC},
    database::byte_array::ByteArray,
    solana_sdk::program_pack::Pack,
    spl_token_interface::state::{Account as TokenAccount, AccountState},
    sqlx::PgPool,
    std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration},
    tokio::sync::{mpsc, watch},
    url::Url,
};

/// A trigger pinned to one slot: the test drives exactly one cycle.
struct FixedTrigger(u64);

#[async_trait]
impl CycleTrigger<SolanaCycle> for FixedTrigger {
    async fn next_cycle(&mut self) -> u64 {
        self.0
    }

    fn current_tip(&self) -> u64 {
        self.0
    }
}

#[derive(Clone)]
struct MockDriverState {
    solution: dto::Solution,
    solves: mpsc::UnboundedSender<dto::SolveRequest>,
    settles: mpsc::UnboundedSender<dto::SettleRequest>,
}

async fn handle_solve(
    State(state): State<MockDriverState>,
    Json(request): Json<dto::SolveRequest>,
) -> Json<serde_json::Value> {
    state.solves.send(request).unwrap();
    Json(
        serde_json::to_value(&dto::SolveResponse {
            solutions: vec![state.solution.clone()],
        })
        .unwrap(),
    )
}

async fn handle_settle(
    State(state): State<MockDriverState>,
    Json(request): Json<dto::SettleRequest>,
) -> Json<serde_json::Value> {
    state.settles.send(request).unwrap();
    Json(
        serde_json::to_value(&dto::SettleResponse {
            tx_signature: Signature([9; 64]),
        })
        .unwrap(),
    )
}

/// Serves `/solve` with one canned solution and records every `/solve` and
/// `/settle`.
async fn spawn_mock_driver(state: MockDriverState) -> SocketAddr {
    let app = Router::new()
        .route("/solve", post(handle_solve))
        .route("/settle", post(handle_settle))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A canned `getMultipleAccounts` entry: an initialized mint of the classic
/// SPL token program with the given decimals.
pub(crate) fn mint_account_json(decimals: u8) -> serde_json::Value {
    solana_testlib::account_json(&solana_testlib::classic_mint(decimals))
}

/// A canned `getMultipleAccounts` entry: an initialized account of the
/// classic SPL token program holding `mint`.
pub(crate) fn token_account_json(mint: [u8; 32]) -> serde_json::Value {
    solana_testlib::token_account_json(
        &solana_sdk::pubkey::Pubkey::new_from_array(mint),
        &solana_sdk::pubkey::Pubkey::default(),
    )
}

/// The settlement state PDA the test providers run under: the delegate the
/// sell token account fixtures approve.
pub(crate) const STATE_PDA: [u8; 32] = [0xDE; 32];

/// A canned `getMultipleAccounts` entry: an initialized account of the
/// classic SPL token program owned by `owner`, holding `amount` of `mint`, with
/// `approved` of it delegated to `delegate` when given.
pub(crate) fn sell_token_account_json(
    owner: [u8; 32],
    mint: [u8; 32],
    amount: u64,
    approved: Option<u64>,
    delegate: [u8; 32],
) -> serde_json::Value {
    let mut data = vec![0; TokenAccount::LEN];
    TokenAccount {
        mint: solana_sdk::pubkey::Pubkey::new_from_array(mint),
        owner: solana_sdk::pubkey::Pubkey::new_from_array(owner),
        amount,
        delegate: approved
            .map(|_| solana_sdk::pubkey::Pubkey::new_from_array(delegate))
            .into(),
        delegated_amount: approved.unwrap_or(0),
        state: AccountState::Initialized,
        ..TokenAccount::default()
    }
    .pack_into_slice(&mut data);
    solana_testlib::account_json(&solana_sdk::account::Account {
        lamports: 2_039_280,
        owner: spl_token_interface::ID,
        data,
        ..Default::default()
    })
}

/// A mock RPC answering one order-account lookup: an initialized token
/// account of the seeded order's buy mint, its sell token account holding and
/// approving the sell amount, then its sell and buy mints. Each canned
/// response serves once, later cuts fail open and keep the orders.
fn mock_rpc() -> SolanaRPC {
    let response = serde_json::json!({
        "context": {"slot": 1u64, "apiVersion": "2.0.0"},
        "value": [
            token_account_json([0xAB; 32]),
            sell_token_account_json([0xAA; 32], [0xAA; 32], 1_000, Some(1_000), STATE_PDA),
            mint_account_json(9),
            mint_account_json(9),
        ],
    });
    SolanaRPC::new_mock_with_mocks(Mocks::from([(RpcRequest::GetMultipleAccounts, response)]))
}

/// The penalty cap USD reference token, outside the seeded order's pair.
const USD_REFERENCE_TOKEN: [u8; 32] = [0xAC; 32];

/// Native prices for the seeded order's pair, at the denominator so scores
/// stay raw surplus, and for the USD reference token at two lamports an atom.
fn test_prices() -> [(solana_sdk::pubkey::Pubkey, Option<u64>); 3] {
    [
        (
            solana_sdk::pubkey::Pubkey::new_from_array(USD_REFERENCE_TOKEN),
            Some(2_000_000_000),
        ),
        (
            solana_sdk::pubkey::Pubkey::new_from_array([0xAA; 32]),
            Some(1_000_000_000),
        ),
        (
            solana_sdk::pubkey::Pubkey::new_from_array([0xAB; 32]),
            Some(1_000_000_000),
        ),
    ]
}

async fn seed_open_order(pool: &PgPool, uid: [u8; 32], tip: i64) {
    crate::test_db::wipe(pool).await;
    sqlx::query("INSERT INTO solana.indexer_state (slot) VALUES ($1)")
        .bind(tip)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"
INSERT INTO solana.orders (uid, owner, sell_token, buy_token, sell_token_account,
    buy_token_account, sell_amount, buy_amount, valid_to, kind,
    partially_fillable, app_data, creation_timestamp, order_pda)
VALUES ($1, $2, $2, $3, $7, $6, 1000, 500, $4, 'sell'::solana.OrderKind, false, $2, now(), $5)
        "#,
    )
    .bind(uid)
    .bind(ByteArray([0xAA; 32]))
    .bind(ByteArray([0xAB; 32]))
    .bind(i64::from(u32::MAX))
    .bind(ByteArray([0xB0; 32]))
    .bind(ByteArray([0xAC; 32]))
    .bind(ByteArray([0xAD; 32]))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO solana.order_pda (order_uid, created_by) VALUES ($1, $2)")
        .bind(uid)
        .bind(ByteArray([0xAA; 32]))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_mock_cycle_dispatches_the_settlement() {
    let pool = crate::test_db::pool().await;
    let uid = [0x11; 32];
    let tip = 500_u64;
    seed_open_order(&pool, uid, i64::try_from(tip).unwrap()).await;
    // The order's app data asks for a 1% partner fee.
    let app_data = ByteArray([0xDA; 32]);
    sqlx::query("UPDATE solana.orders SET app_data = $1 WHERE uid = $2")
        .bind(app_data)
        .bind(ByteArray(uid))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO solana.app_data (contract_app_data, full_app_data) VALUES ($1, $2) ON \
         CONFLICT DO NOTHING",
    )
    .bind(app_data)
    .bind(
        format!(
            r#"{{"metadata":{{"partnerFee":{{"bps":100,"recipient":"{}"}}}}}}"#,
            solana_sdk::pubkey::Pubkey::new_from_array([0xFA; 32])
        )
        .into_bytes(),
    )
    .execute(&pool)
    .await
    .unwrap();

    // Selling 1000 for at least 500 and receiving 600 clears the limit by
    // 100. The surplus policy took half of what cleared the limit before it,
    // another 100. The 1% partner fee came first and took 7 off the 707
    // bought before both, so the solution scores 207 and wins.
    let fees = ProtocolFees::new(
        toml::from_str(
            r#"
            max-partner-fee = 0.01

            [[policies]]
            kind.surplus = { factor = 0.5, max-volume-factor = 0.9 }
            order-class = "any"
            "#,
        )
        .unwrap(),
    );
    // Half the order's 1000 lamports of sell volume is 500, over the bound
    // of 100 reference atoms. The bound is 200 lamports only at the price
    // the cut fetches, the calculator starts at half of it.
    let penalty_cap_config = crate::infra::config::PenaltyCap {
        default_factor: 0.5.try_into().unwrap(),
        absolute_cap_usd: 100.,
        usd_reference_token: solana_sdk::pubkey::Pubkey::new_from_array(USD_REFERENCE_TOKEN),
        overrides: Vec::new(),
    };
    let penalty_caps = Arc::new(PenaltyCapCalculator::new(
        &penalty_cap_config,
        Pubkey([0xFE; 32]),
        0,
        1_000_000_000,
    ));
    let solution = dto::Solution {
        solution_id: 7,
        solver: Pubkey([0xCC; 32]),
        orders: HashMap::from([(
            IntentHash(uid),
            dto::TradedAmounts {
                executed_sell: 1000,
                executed_buy: 600,
                fee: Some(25),
            },
        )]),
    };
    let wrapped_native = Pubkey([0xFE; 32]);
    let (solves, mut solved) = mpsc::unbounded_channel();
    let (settles, mut settled) = mpsc::unbounded_channel();
    let addr = spawn_mock_driver(MockDriverState {
        solution,
        solves,
        settles,
    })
    .await;
    let driver = Arc::new(Driver::new(
        "mock".to_string(),
        &Url::parse(&format!("http://{addr}")).unwrap(),
        Pubkey([0xCC; 32]),
    ));

    // Stage probes: pinpoint the failing phase before driving the loop.
    {
        let provider = DbAuctionProvider::new(
            pool.clone(),
            mock_rpc(),
            150,
            Duration::ZERO,
            NativePrices::seeded(test_prices()),
            solana_sdk::pubkey::Pubkey::new_from_array(STATE_PDA),
            fees.clone(),
            Arc::new(BannedUsers::none()),
            Some(Arc::clone(&penalty_caps)),
        );
        let NextAuction::Auction(auction) = provider.cut_auction(&tip).await else {
            panic!("auction cut");
        };
        assert_eq!(auction.orders.len(), 1, "open order in the auction");
        assert_eq!(
            auction.orders[0].penalty_cap,
            Some(200),
            "cap bound by the USD price the cut fetched"
        );
        let competition =
            DriverCompetition::new(vec![Arc::clone(&driver)], Duration::from_secs(6), true);
        let solutions = competition.solve(&auction).await;
        assert_eq!(solutions.len(), 1, "driver solution converted");
        let solve = solved.recv().await.unwrap();
        assert_eq!(
            solve.orders[0].protocol_fees,
            vec![
                dto::FeePolicy::Volume {
                    factor: 0.01,
                    origin: dto::Origin::Partner,
                },
                dto::FeePolicy::Surplus {
                    factor: 0.5,
                    max_volume_factor: 0.9,
                    origin: dto::Origin::Protocol,
                },
            ],
            "policies forwarded to the driver, with their origin"
        );
        let ranking = SolanaArbitrator::new(1, wrapped_native).arbitrate(solutions, &auction);
        assert_eq!(ranking.winner_count(), 1, "solution won");
    }

    let (slots, slot_watch) = watch::channel(tip);
    let windows = SettlementWindows::new(pool.clone(), slot_watch);
    let mut auction_loop = AuctionLoop::new(
        Box::new(FixedTrigger(tip)),
        Box::new(DbAuctionProvider::new(
            pool.clone(),
            mock_rpc(),
            150,
            Duration::ZERO,
            NativePrices::seeded(test_prices()),
            solana_sdk::pubkey::Pubkey::new_from_array(STATE_PDA),
            fees.clone(),
            Arc::new(BannedUsers::none()),
            Some(Arc::clone(&penalty_caps)),
        )),
        Box::new(DriverCompetition::new(
            vec![Arc::clone(&driver)],
            Duration::from_secs(6),
            true,
        )),
        Box::new(SolanaArbitrator::new(1, wrapped_native)),
        Box::new(DriverExecutor::new(vec![driver], windows.clone(), None)),
        Box::new(CompetitionObserver::new(pool.clone(), windows.clone())),
        25,
        Probes {
            liveness: Arc::new(Liveness::new(Duration::from_secs(300))),
            startup: Default::default(),
        },
    );
    auction_loop.run_cycle().await;

    let settle = tokio::time::timeout(Duration::from_secs(5), settled.recv())
        .await
        .expect("settlement dispatched before the timeout")
        .expect("settle channel open");
    assert_eq!(settle.solution_id, 7);
    assert!(settle.auction_id > 0);
    // The dispatch opened a settlement-execution window.
    let open_windows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM solana.settlement_executions WHERE outcome IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open_windows, 1);
    // The competition was persisted: the snapshot row, the proposed solution
    // under its generated uid, its execution, and the window keyed by the
    // same uid.
    let snapshots: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.competition_auctions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(snapshots, 1);
    let caps: Vec<i64> = sqlx::query_scalar(
        "SELECT unnest(penalty_caps_native)::bigint FROM solana.competition_auctions",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(caps, [200]);
    let (solution_uid, solver_id, is_winner, filtered_out, score): (i64, i64, bool, bool, String) =
        sqlx::query_as(
            "SELECT uid, id, is_winner, filtered_out, score::text FROM solana.proposed_solutions",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (
            solution_uid,
            solver_id,
            is_winner,
            filtered_out,
            score.as_str()
        ),
        (0, 7, true, false, "207")
    );
    // The sole winner's reference score: the winners' total without it, zero.
    let (reference_solver, reference_score): (Vec<u8>, String) =
        sqlx::query_as("SELECT solver, reference_score::text FROM solana.reference_scores")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (reference_solver.as_slice(), reference_score.as_str()),
        (&[0xCC; 32][..], "0")
    );
    let (executed_sell, executed_buy, fee): (String, String, Option<String>) = sqlx::query_as(
        "SELECT executed_sell::text, executed_buy::text, fee::text FROM \
         solana.proposed_trade_executions WHERE solution_uid = 0",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            executed_sell.as_str(),
            executed_buy.as_str(),
            fee.as_deref()
        ),
        ("1000", "600", Some("25"))
    );
    // The traded order's policies are stored in the EVM columns, with their
    // origin.
    type Policy = (String, Option<f64>, Option<f64>, Option<f64>, String);
    let policies: Vec<Policy> = sqlx::query_as(
        "SELECT kind::text, surplus_factor, surplus_max_volume_factor, volume_factor, \
         origin::text FROM solana.fee_policies WHERE auction_id = $1 AND order_uid = $2 ORDER BY \
         application_order",
    )
    .bind(settle.auction_id)
    .bind(ByteArray(uid))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        policies,
        vec![
            (
                "volume".to_string(),
                None,
                None,
                Some(0.01),
                "partner".to_string()
            ),
            (
                "surplus".to_string(),
                Some(0.5),
                Some(0.9),
                None,
                "protocol".to_string()
            ),
        ]
    );
    let window_uid: i64 =
        sqlx::query_scalar("SELECT solution_uid FROM solana.settlement_executions")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(window_uid, 0);
    // The dispatched order is held out of the next cut until the indexer has
    // processed its deadline slot. The hold comes from the persisted
    // competition alone, so a fresh provider also stands in for a restart.
    // The lag gate stays out of the way, the watermark is still at the
    // dispatch tip.
    let held_provider = DbAuctionProvider::new(
        pool.clone(),
        mock_rpc(),
        u64::MAX,
        Duration::ZERO,
        NativePrices::seeded(test_prices()),
        solana_sdk::pubkey::Pubkey::new_from_array(STATE_PDA),
        fees,
        Arc::new(BannedUsers::none()),
        Some(Arc::clone(&penalty_caps)),
    );
    penalty_caps.set_usd_price(1_000_000_000);
    assert!(
        matches!(
            held_provider.cut_auction(&(tip + 25)).await,
            NextAuction::Empty
        ),
        "in-flight order excluded from the cut"
    );
    assert_eq!(
        penalty_caps.absolute_cap(),
        200,
        "a cut without orders still refreshes the USD price"
    );
    // The dispatch task times the window out once the tip reaches the
    // deadline and the indexer has processed it. The same watermark releases
    // the hold.
    sqlx::query("UPDATE solana.indexer_state SET slot = $1")
        .bind(i64::try_from(tip + 25).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    slots.send(tip + 25).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let outcome: Option<String> =
                sqlx::query_scalar("SELECT outcome FROM solana.settlement_executions")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if let Some(outcome) = outcome {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("window timed out before the timeout");
    assert_eq!(outcome, "timeout");
    assert!(
        matches!(
            held_provider.cut_auction(&(tip + 25)).await,
            NextAuction::Auction(_)
        ),
        "order returns once the indexer has processed its deadline"
    );
    // The cycle reported the order's auction progress and the later cuts its
    // hold-out. The writes are detached, so they can land after the cuts
    // return.
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut events: Vec<String> =
                sqlx::query_scalar("SELECT label::text FROM solana.order_events")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            if events.len() == 3 {
                events.sort();
                return events;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("order events written before the timeout");
    assert_eq!(events, ["executing", "filtered", "ready"]);
}

/// A cut leaves out an order waiting for its quote decision and takes it
/// once the order waited out the grace period.
#[tokio::test]
#[ignore = "needs the solana.* schema applied to the local database"]
async fn solana_db_cut_holds_an_order_until_its_quote_grace_period_passes() {
    let pool = crate::test_db::pool().await;
    let tip = 500_u64;
    seed_open_order(&pool, [0x11; 32], i64::try_from(tip).unwrap()).await;
    sqlx::query(
        "UPDATE solana.orders SET quote_pending = true, creation_timestamp = now() - interval '5 \
         seconds'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let provider = |grace_period| {
        DbAuctionProvider::new(
            pool.clone(),
            mock_rpc(),
            150,
            grace_period,
            NativePrices::seeded(test_prices()),
            solana_sdk::pubkey::Pubkey::new_from_array(STATE_PDA),
            ProtocolFees::default(),
            Arc::new(BannedUsers::none()),
            None,
        )
    };
    assert!(
        matches!(
            provider(Duration::from_secs(60)).cut_auction(&tip).await,
            NextAuction::Empty
        ),
        "order held within the grace period"
    );
    assert!(
        matches!(
            provider(Duration::from_secs(1)).cut_auction(&tip).await,
            NextAuction::Auction(_)
        ),
        "order cut once the grace period passed"
    );
}

#[tokio::test]
async fn a_driver_address_drops_solutions_under_other_keys() {
    let (solves, _solved) = mpsc::unbounded_channel();
    let (settles, _settled) = mpsc::unbounded_channel();
    let addr = spawn_mock_driver(MockDriverState {
        solution: dto::Solution {
            solution_id: 1,
            solver: Pubkey([0xCC; 32]),
            orders: HashMap::new(),
        },
        solves,
        settles,
    })
    .await;
    let url = Url::parse(&format!("http://{addr}")).unwrap();
    let auction = Auction {
        id: 1,
        orders: vec![],
        native_prices: HashMap::new(),
    };
    for (address, kept) in [(Pubkey([0xCC; 32]), 1), (Pubkey([0xDD; 32]), 0)] {
        let driver = Arc::new(Driver::new("mock".to_string(), &url, address));
        let competition = DriverCompetition::new(vec![driver], Duration::from_secs(6), true);
        assert_eq!(competition.solve(&auction).await.len(), kept, "{address:?}");
    }
}
