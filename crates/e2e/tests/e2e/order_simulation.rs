use {
    alloy::{
        primitives::{Address, ruint::aliases::U256},
        providers::Provider,
        rpc::types::{
            AccessList,
            TransactionRequest,
            state::{AccountOverride, StateOverride},
        },
    },
    app_data::Hook,
    configs::test_util::TestDefault,
    e2e::setup::{
        API_HOST,
        OnchainComponents,
        Services,
        TIMEOUT,
        run_test,
        safe::Safe,
        wait_for_condition,
    },
    ethrpc::{Web3, alloy::CallBuilderExt},
    model::{
        order::{
            BUY_ETH_ADDRESS,
            BuyTokenDestination,
            OrderCreation,
            OrderCreationAppData,
            OrderKind,
            SellTokenSource,
        },
        signature::EcdsaSigningScheme,
    },
    number::units::EthUnit,
    orderbook::dto::OrderSimulationResult,
    reqwest::StatusCode,
    serde_json::json,
    simulator::tenderly::dto::{BlockHeader, SimulationType},
};

#[tokio::test]
#[ignore]
async fn local_node_order_simulation() {
    run_test(order_simulation).await;
}

#[tokio::test]
#[ignore]
async fn local_node_custom_order_simulation() {
    run_test(custom_order_simulation).await;
}

#[tokio::test]
#[ignore]
async fn local_node_order_simulation_partial_fill() {
    run_test(order_simulation_partial_fill).await;
}

#[tokio::test]
#[ignore]
async fn local_node_custom_order_simulation_needs_access_list() {
    run_test(custom_order_simulation_needs_access_list).await;
}

/// Settlements can be submitted with access lists, which pay for cold state
/// accesses upfront. This order only settles with such an access list:
/// - its pre-hook (a Safe transaction approving the vault relayer) only fits
///   its gas limit with it
/// - the settlement pays out native ETH with Solidity's `transfer`, whose 2300
///   gas stipend only suffices for a Safe receiver if the access list covers
///   what the Safe's `receive` touches
///
/// The settlement only reaches the payout once the approval works, so nodes
/// that trace `eth_createAccessList` calls only once (like anvil) need
/// several calls to find the complete access list.
async fn custom_order_simulation_needs_access_list(web3: Web3) {
    // The hook needs ~52.5k gas with the access list and ~69.6k without it.
    const HOOK_GAS_LIMIT: u64 = 61_000;

    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(10u64.eth()).await;
    let [trader] = onchain.make_accounts(1u64.eth()).await;
    let owner = Safe::deploy(trader.clone(), web3.provider.clone()).await;
    let receiver = Safe::deploy(trader.clone(), web3.provider.clone()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;

    let sell_amount = 1u64.eth();
    token.mint(owner.address(), sell_amount).await;
    let approval = owner.sign_transaction(
        *token.address(),
        token
            .approve(onchain.contracts().allowance, sell_amount)
            .calldata()
            .to_vec(),
        owner.nonce().await,
    );
    let pre_hook = Hook {
        target: owner.address(),
        call_data: approval.calldata().to_vec(),
        gas_limit: HOOK_GAS_LIMIT,
    };
    let app_data = json!({ "metadata": { "hooks": { "pre": [pre_hook] } } }).to_string();

    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            configs::autopilot::Configuration::test("test_solver", solver.address()),
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    let mut order = OrderCreation {
        sell_token: *token.address(),
        buy_token: BUY_ETH_ADDRESS,
        sell_amount,
        buy_amount: 1u64.eth(),
        kind: OrderKind::Sell,
        receiver: receiver.address().into(),
        valid_to: model::time::now_in_epoch_seconds() + 100,
        app_data: OrderCreationAppData::Full {
            full: app_data.clone(),
        },
        ..Default::default()
    };
    owner.sign_order(&mut order, &onchain);
    let request = orderbook::dto::OrderSimulationRequest {
        sell_token: order.sell_token,
        buy_token: order.buy_token,
        sell_amount: order.sell_amount.try_into().unwrap(),
        buy_amount: order.buy_amount,
        kind: order.kind,
        owner: owner.address(),
        receiver: order.receiver,
        sell_token_balance: order.sell_token_balance,
        buy_token_balance: order.buy_token_balance,
        app_data,
        block_number: None,
        signature: order.signature,
        fee_amount: order.fee_amount,
        valid_to: order.valid_to,
        partially_fillable: order.partially_fillable,
    };

    let response = services
        .client()
        .post(format!("{API_HOST}/restricted/api/v1/debug/simulation"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert!(result.error.is_none(), "{:?}", result.error);

    // Replaying the simulation without its access list shows that the order
    // needs it.
    let simulation = result.tenderly_request;
    let state_overrides: StateOverride = simulation
        .state_objects
        .unwrap_or_default()
        .into_iter()
        .map(|(account, state)| {
            let account_override = AccountOverride {
                balance: state.balance,
                code: state.code,
                state_diff: state.storage,
                ..Default::default()
            };
            (account, account_override)
        })
        .collect();
    let tx = TransactionRequest::default()
        .from(simulation.from)
        .to(simulation.to)
        .input(simulation.input.into())
        .gas_limit(simulation.gas.unwrap());
    // The tenderly request simulates at the start of the next block.
    let block = simulation.block_number.unwrap() - 1;
    let replay = |tx: TransactionRequest| {
        web3.provider
            .call(tx)
            .overrides(state_overrides.clone())
            .block(block.into())
    };
    let access_list: AccessList = simulation
        .access_list
        .expect("simulation has an access list")
        .into();
    replay(tx.clone().access_list(access_list)).await.unwrap();
    replay(tx).await.unwrap_err();
}

async fn custom_order_simulation(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(10u64.eth()).await;
    let [trader] = onchain.make_accounts(1u64.eth()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;

    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            configs::autopilot::Configuration::test("test_solver", solver.address()),
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    let client = services.client();
    let valid_to = model::time::now_in_epoch_seconds() + 100;

    let sell_amount = 1u64.eth();
    let app_data = "{}";

    // Sign an OrderCreation with the same fields the simulation will encode.
    // simulate_custom_order hashes `app_data` with keccak256;
    // OrderCreation::Full does the same, so the signature covers exactly
    // the same OrderData hash.
    let signed = OrderCreation {
        sell_token: *token.address(),
        buy_token: *onchain.contracts().weth.address(),
        sell_amount,
        buy_amount: 1u64.eth(),
        kind: OrderKind::Sell,
        receiver: Address::default().into(),
        sell_token_balance: SellTokenSource::Erc20,
        buy_token_balance: BuyTokenDestination::Erc20,
        fee_amount: U256::ZERO,
        valid_to,
        app_data: OrderCreationAppData::Full {
            full: app_data.to_string(),
        },
        partially_fillable: false,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    let request = orderbook::dto::OrderSimulationRequest {
        sell_token: signed.sell_token,
        buy_token: signed.buy_token,
        sell_amount: signed.sell_amount.try_into().unwrap(),
        buy_amount: signed.buy_amount,
        kind: signed.kind,
        owner: trader.address(),
        receiver: signed.receiver,
        sell_token_balance: signed.sell_token_balance,
        buy_token_balance: signed.buy_token_balance,
        app_data: app_data.to_string(),
        block_number: None,
        signature: signed.signature,
        fee_amount: signed.fee_amount,
        valid_to: signed.valid_to,
        partially_fillable: signed.partially_fillable,
    };

    // Trader has no sell tokens — simulation should revert.
    let response = client
        .post(format!("{API_HOST}/restricted/api/v1/debug/simulation"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert!(
        result.error.is_some(),
        "expected simulation error when trader has no funds"
    );
    assert!(result.error.unwrap().contains("reverted"));

    // Fund the trader and approve the vault relayer.
    token.mint(trader.address(), sell_amount).await;
    token
        .approve(onchain.contracts().allowance, sell_amount)
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    // Simulation should now succeed.
    let response = client
        .post(format!("{API_HOST}/restricted/api/v1/debug/simulation"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert!(
        result.error.is_none(),
        "expected simulation to pass after funding the trader"
    );
}

async fn order_simulation(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(10u64.eth()).await;
    let [trader] = onchain.make_accounts(10u64.eth()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;

    // Fund trader so the order passes balance validation at submission time.
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(3u64.eth())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .approve(onchain.contracts().allowance, 3u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            configs::autopilot::Configuration::test("test_solver", solver.address()),
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    // The order is intentionally unfillable by any real solver (buy_amount
    // is well beyond what 2 WETH could ever buy out of the 1000:1000 pool)
    // so the autopilot never settles it on-chain while this test runs. The
    // debug/simulation endpoint uses a Fake solver that provides the buy
    // tokens itself, so pool liquidity doesn't matter for the assertions
    // below — but a real settlement would, because it would mark the order
    // as filled and every subsequent simulation would revert with
    // "GPv2: order filled".
    let order = OrderCreation {
        sell_token: *onchain.contracts().weth.address(),
        sell_amount: 2u64.eth(),
        buy_token: *token.address(),
        buy_amount: 1_000u64.eth(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        kind: OrderKind::Buy,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let uid = services.create_order(&order).await.unwrap();

    // Transfer all WETH away from the trader — now they have no sell-token
    // balance. The current block becomes the "no funds" snapshot.
    let burn = Address::from([0x42u8; 20]);
    onchain
        .contracts()
        .weth
        .transfer(burn, 3u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();
    let block_no_funds = web3.provider.get_block_number().await.unwrap();

    // Re-deposit WETH. The current block now has the trader fully funded again.
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(3u64.eth())
        .send_and_watch()
        .await
        .unwrap();
    let block_with_funds = web3.provider.get_block_number().await.unwrap();

    let client = services.client();

    // Simulation at the block where the trader had no WETH must fail.
    let response = client
        .get(format!(
            "{API_HOST}/restricted/api/v1/debug/simulation/{uid}?block_number={block_no_funds}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert!(
        result.error.is_some(),
        "expected simulation failure at block {block_no_funds} (no funds), got success"
    );
    assert!(result.error.unwrap().contains("reverted"));

    // Simulation at the block where the trader has WETH must succeed.
    let response = client
        .get(format!(
            "{API_HOST}/restricted/api/v1/debug/simulation/{uid}?block_number={block_with_funds}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert_eq!(
        result.error, None,
        "expected simulation success at block {block_with_funds} (funded), got error: {:?}",
        result.error
    );

    // Simulation at the latest block (block_number parameter omitted), must
    // succeed.
    let response = client
        .get(format!(
            "{API_HOST}/restricted/api/v1/debug/simulation/{uid}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert_eq!(
        result.error, None,
        "expected simulation success at block {block_with_funds} (funded), got error: {:?}",
        result.error
    );

    let tenderly = result.tenderly_request;
    // check if the fields that are directly derived from the simulation have
    // correct values in the tenderly request object
    assert_eq!(tenderly.to, *onchain.contracts().gp_settlement.address());
    assert_eq!(tenderly.simulation_type, Some(SimulationType::Full));
    assert_eq!(tenderly.value, None);
    // The replay runs in the next block but needs the timestamp of the block
    // the node simulated on.
    let simulated_block = web3
        .provider
        .get_block((tenderly.block_number.unwrap() - 1).into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tenderly.block_header,
        Some(BlockHeader::with_timestamp(
            simulated_block.header.timestamp
        ))
    );
}

// Uses a shallow pool to force a partial fill (same setup as partial_fill.rs).
// The test verifies two things:
//
// 1. Before any on-chain fill: filledAmount=0, full 4 WETH needed; trader only
//    has 1 WETH → simulation must fail.
//
// 2. After ~2 WETH is settled on-chain (pool depth limits the fill): the
//    simulator reads filledAmount from the settlement contract and only
//    simulates the ~2 WETH remaining.  Trader holds ~2 WETH, so simulation must
//    pass.  If the simulator did NOT read on-chain state it would try to
//    simulate the full 4 WETH and revert (trader only has ~2 WETH).
async fn order_simulation_partial_fill(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(10u64.eth()).await;
    let [trader] = onchain.make_accounts(10u64.eth()).await;
    // Shallow pool forces the solver to only partially fill the order
    // (same pool size as partial_fill.rs).
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(10u64.eth(), 10u64.eth())
        .await;

    // Fund with 4 WETH so the order passes balance validation on submission.
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(4u64.eth())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .approve(onchain.contracts().allowance, 4u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    let services = Services::new(&onchain).await;
    services.start_protocol(solver.clone()).await;

    // Same order as partial_fill.rs: pool can only fill ~2 WETH at this price.
    let order = OrderCreation {
        sell_token: *onchain.contracts().weth.address(),
        sell_amount: 4u64.eth(),
        buy_token: *token.address(),
        buy_amount: 3u64.eth(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        kind: OrderKind::Sell,
        partially_fillable: true,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let uid = services.create_order(&order).await.unwrap();

    // Before any block is minted the autopilot has not yet processed the order.
    // Burn 3 WETH so the trader holds only 1 WETH; filledAmount is still 0.
    let burn = Address::from([0x42u8; 20]);
    onchain
        .contracts()
        .weth
        .transfer(burn, 3u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    let client = services.client();

    // filledAmount=0 on-chain; full 4 WETH needed; trader only has 1 → must
    // fail.
    let response = client
        .get(format!(
            "{API_HOST}/restricted/api/v1/debug/simulation/{uid}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();
    assert!(
        result.error.is_some(),
        "expected simulation failure: filledAmount=0 so full 4 WETH is needed, but trader has 1"
    );
    assert!(result.error.unwrap().contains("reverted"));

    // Restore 4 WETH so the solver can actually execute the partial fill.
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(3u64.eth())
        .send_and_watch()
        .await
        .unwrap();

    // Trigger the autopilot to pick up the order and settle a partial fill.
    onchain.mint_block().await;

    let trade_happened = || async {
        !token
            .balanceOf(trader.address())
            .call()
            .await
            .unwrap()
            .is_zero()
    };
    wait_for_condition(TIMEOUT, trade_happened).await.unwrap();

    // Simulation must pass.  After the ~2 WETH partial fill:
    //   - filledAmount ≈ 2 WETH on-chain
    //   - remaining sell ≈ 2 WETH
    //   - trader WETH balance ≈ 2 WETH  (started with 4, ~2 sold)
    // Without reading on-chain fill state the simulator would need the full
    // 4 WETH from the trader (who only holds ~2) and revert.
    let response = client
        .get(format!(
            "{API_HOST}/restricted/api/v1/debug/simulation/{uid}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response.json::<OrderSimulationResult>().await.unwrap();

    assert_eq!(
        result.error, None,
        "expected simulation success after partial fill (on-chain filledAmount reduces the \
         simulated sell amount to match trader balance), got error: {:?}",
        result.error
    );
}
