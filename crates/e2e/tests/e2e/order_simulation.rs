use {
    crate::wrapper::{EMPTY_WRAPPER_MAINNET, FORK_BLOCK_MAINNET},
    alloy::{
        primitives::{Address, address, ruint::aliases::U256},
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
        TestAccount,
        run_forked_test_with_block_number,
        run_test,
        safe::Safe,
        wait_for_condition,
    },
    ethrpc::{Web3, alloy::CallBuilderExt},
    model::{
        DomainSeparator,
        order::{
            BUY_ETH_ADDRESS,
            BuyTokenDestination,
            Order,
            OrderCreation,
            OrderCreationAppData,
            OrderKind,
            OrderMetadata,
            SellTokenSource,
        },
        signature::{EcdsaSigningScheme, Signature},
    },
    number::units::EthUnit,
    orderbook::dto::OrderSimulationResult,
    reqwest::StatusCode,
    serde_json::json,
    shared::order_creation_simulation::{
        OrderCreationSimulator,
        OrderSimulating,
        OrderSimulationError,
        RevertCause,
        SimulationSuccess,
    },
    simulator::{simulation_builder::SettlementSimulator, tenderly::dto::SimulationType},
    std::sync::Arc,
};

const USDC_MAINNET: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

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

#[tokio::test]
#[ignore]
async fn local_node_order_creation_simulation_explains_reverts() {
    run_test(order_creation_simulation_explains_reverts).await;
}

/// The order creation simulation pins reverts on the first thing that went
/// wrong, and judges the sell token balance and allowance after the pre-hooks
/// ran. It still accepts orders of owners who aren't fully funded yet but
/// approved all sell tokens, or hold and approved some, without hooks.
async fn order_creation_simulation_explains_reverts(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;
    let [
        trader,
        unapproved,
        unfunded,
        underapproved,
        hook_funded,
        funder,
        safe_owner,
    ] = onchain.make_accounts(1u64.eth()).await;
    let safe = Safe::deploy(safe_owner, web3.provider.clone()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;
    let sell_amount = 1u64.eth();
    let contracts = onchain.contracts();

    for account in [&trader, &unapproved, &underapproved] {
        token.mint(account.address(), sell_amount).await;
    }
    for (account, allowance) in [
        (&trader, sell_amount),
        (&unfunded, sell_amount),
        (&underapproved, U256::ONE),
        (&hook_funded, U256::ONE),
    ] {
        token
            .approve(contracts.allowance, allowance)
            .from(account.address())
            .send_and_watch()
            .await
            .unwrap();
    }
    // `unapproved` didn't approve the trampoline, so this hook reverts.
    let broken_hook = Hook {
        target: *token.address(),
        call_data: token
            .transferFrom(unapproved.address(), trader.address(), sell_amount)
            .calldata()
            .to_vec(),
        gas_limit: 100_000,
    };
    // `hook_funded` holds no tokens and approved a single one. Its pre-hook
    // pulls the sell tokens in from `funder`, so only the allowance is missing.
    token.mint(funder.address(), sell_amount).await;
    token
        .approve(*contracts.hooks.address(), sell_amount)
        .from(funder.address())
        .send_and_watch()
        .await
        .unwrap();
    let funding_hook = Hook {
        target: *token.address(),
        call_data: token
            .transferFrom(funder.address(), hook_funded.address(), sell_amount)
            .calldata()
            .to_vec(),
        gas_limit: 100_000,
    };
    let funding_app_data =
        json!({ "metadata": { "hooks": { "pre": [funding_hook] } } }).to_string();

    let simulator = CreationSimulator::new(&web3, &onchain).await;

    let order = |app_data: &str| OrderCreation {
        sell_token: *token.address(),
        buy_token: *contracts.weth.address(),
        sell_amount,
        buy_amount: 1u64.eth(),
        kind: OrderKind::Sell,
        valid_to: model::time::now_in_epoch_seconds() + 300,
        app_data: OrderCreationAppData::Full {
            full: app_data.to_string(),
        },
        ..Default::default()
    };
    let sign = |order: OrderCreation, account: &TestAccount| {
        order.sign(
            EcdsaSigningScheme::Eip712,
            &contracts.domain_separator,
            &account.signer,
        )
    };

    assert_eq!(
        simulator
            .revert_cause(sign(order("{}"), &unapproved), unapproved.address())
            .await,
        RevertCause::InsufficientAllowance
    );
    // Not funded yet, but it approved all the sell tokens.
    simulator
        .simulate(sign(order("{}"), &unfunded), unfunded.address())
        .await
        .unwrap();
    assert_eq!(
        simulator
            .revert_cause(
                OrderCreation {
                    full_balance_check: true,
                    ..sign(order("{}"), &unfunded)
                },
                unfunded.address()
            )
            .await,
        RevertCause::InsufficientBalance
    );
    // Holds and approved some sell tokens.
    simulator
        .simulate(sign(order("{}"), &underapproved), underapproved.address())
        .await
        .unwrap();
    // Shows that balance and allowance are read after the pre-hook: before it,
    // `hook_funded` has no tokens, and since the balance is checked first,
    // reading then would report an insufficient balance. The tokens from the
    // hook don't count as holding some though, so the order still reverts.
    assert_eq!(
        simulator
            .revert_cause(
                sign(order(&funding_app_data), &hook_funded),
                hook_funded.address()
            )
            .await,
        RevertCause::InsufficientAllowance
    );

    // The safe accepts the signature but holds a single sell token. Its
    // pre-hook approves all of them, which doesn't count as having approved
    // some, so the order still reverts.
    token.mint(safe.address(), U256::ONE).await;
    let approval = safe.sign_transaction(
        *token.address(),
        token
            .approve(contracts.allowance, sell_amount)
            .calldata()
            .to_vec(),
        safe.nonce().await,
    );
    let approving_hook = Hook {
        target: safe.address(),
        call_data: approval.calldata().to_vec(),
        gas_limit: 100_000,
    };
    let mut safe_order =
        order(&json!({ "metadata": { "hooks": { "pre": [approving_hook] } } }).to_string());
    safe.sign_order(&mut safe_order, &onchain);
    assert_eq!(
        simulator
            .revert_cause(safe_order.clone(), safe.address())
            .await,
        RevertCause::InsufficientBalance
    );
    // The signature no longer matches the order.
    let tampered_order = OrderCreation {
        buy_amount: 2u64.eth(),
        ..safe_order
    };
    assert_eq!(
        simulator.revert_cause(tampered_order, safe.address()).await,
        RevertCause::InvalidEip1271Signature
    );
    // EOAs can't verify EIP-1271 signatures.
    let eoa_eip1271_order = OrderCreation {
        signature: Signature::Eip1271(vec![0x01]),
        ..order("{}")
    };
    assert_eq!(
        simulator
            .revert_cause(eoa_eip1271_order, unapproved.address())
            .await,
        RevertCause::InvalidEip1271Signature
    );

    // The sell token transfer fails too, but the pre-hook failed first. So the
    // order is rejected, although `unfunded` approved all sell tokens.
    let pre_hook_app_data =
        json!({ "metadata": { "hooks": { "pre": [broken_hook] } } }).to_string();
    let cause = simulator
        .revert_cause(
            sign(order(&pre_hook_app_data), &unfunded),
            unfunded.address(),
        )
        .await;
    assert!(
        matches!(&cause, RevertCause::PreHookFailed { target, .. } if target == token.address()),
        "{cause:?}"
    );
    // The simulation has less gas than the hook asks for.
    let greedy_hook = Hook {
        target: *token.address(),
        call_data: token.balanceOf(trader.address()).calldata().to_vec(),
        gas_limit: 20_000_000,
    };
    let greedy_app_data = json!({ "metadata": { "hooks": { "pre": [greedy_hook] } } }).to_string();
    assert_eq!(
        simulator
            .revert_cause(sign(order(&greedy_app_data), &trader), trader.address())
            .await,
        RevertCause::HookGasLimitTooHigh
    );

    let eth_order = |receiver: Address| OrderCreation {
        buy_token: BUY_ETH_ADDRESS,
        receiver: receiver.into(),
        ..order("{}")
    };
    simulator
        .simulate(sign(eth_order(trader.address()), &trader), trader.address())
        .await
        .unwrap();
    // The token contract can't receive ETH.
    let cause = simulator
        .revert_cause(sign(eth_order(*token.address()), &trader), trader.address())
        .await;
    assert!(
        matches!(cause, RevertCause::PayoutFailed { .. }),
        "{cause:?}"
    );
}

#[tokio::test]
#[ignore]
async fn forked_node_mainnet_order_creation_simulation_detects_unallowlisted_wrapper() {
    run_forked_test_with_block_number(
        order_creation_simulation_detects_unallowlisted_wrapper,
        std::env::var("FORK_URL_MAINNET")
            .expect("FORK_URL_MAINNET must be set to run forked tests"),
        FORK_BLOCK_MAINNET,
    )
    .await;
}

/// `EmptyWrapper` isn't an allowlisted solver, so `settle()` rejects it as its
/// caller.
async fn order_creation_simulation_detects_unallowlisted_wrapper(web3: Web3) {
    let mut onchain = OnchainComponents::deployed(web3.clone()).await;
    let [trader] = onchain.make_accounts(1u64.eth()).await;
    let app_data = json!({
        "metadata": {
            "wrappers": [{ "address": EMPTY_WRAPPER_MAINNET, "data": "0x", "isOmittable": false }]
        }
    })
    .to_string();
    let order = OrderCreation {
        sell_token: *onchain.contracts().weth.address(),
        buy_token: USDC_MAINNET,
        sell_amount: 1u64.eth(),
        buy_amount: U256::ONE,
        kind: OrderKind::Sell,
        valid_to: model::time::now_in_epoch_seconds() + 300,
        app_data: OrderCreationAppData::Full { full: app_data },
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    let simulator = CreationSimulator::new(&web3, &onchain).await;

    assert_eq!(
        simulator.revert_cause(order, trader.address()).await,
        RevertCause::CallerNotSolver {
            caller: EMPTY_WRAPPER_MAINNET
        }
    );
}

/// Simulates orders the way the orderbook does when they get placed.
struct CreationSimulator {
    simulator: OrderCreationSimulator,
    domain_separator: DomainSeparator,
}

impl CreationSimulator {
    async fn new(web3: &Web3, onchain: &OnchainComponents) -> Self {
        let contracts = onchain.contracts();
        let settlement_simulator = SettlementSimulator::new(
            contracts.gp_settlement.clone(),
            contracts
                .flashloan_router
                .as_ref()
                .map_or(Address::ZERO, |router| *router.address()),
            *contracts.hooks.address(),
            *contracts.weth.address(),
            16_777_215,
            Arc::new(balance_overrides::StateOverrides::new(web3.clone())),
            ethrpc::block_stream::current_block_ws_stream(
                web3.provider.clone(),
                e2e::nodes::NODE_WS_HOST.parse().unwrap(),
            )
            .await
            .unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
        Self {
            simulator: OrderCreationSimulator::new(settlement_simulator),
            domain_separator: contracts.domain_separator,
        }
    }

    async fn simulate(
        &self,
        order: OrderCreation,
        owner: Address,
    ) -> Result<SimulationSuccess, OrderSimulationError> {
        let OrderCreationAppData::Full { full: app_data } = &order.app_data else {
            panic!("the simulation needs the full app data");
        };
        let data = order.data();
        let simulated_order = Order {
            metadata: OrderMetadata {
                owner,
                uid: data.uid(&self.domain_separator, owner),
                ..Default::default()
            },
            data,
            signature: order.signature.clone(),
            ..Default::default()
        };
        self.simulator
            .simulate(&simulated_order, app_data, order.full_balance_check)
            .await
    }

    async fn revert_cause(&self, order: OrderCreation, owner: Address) -> RevertCause {
        match self.simulate(order, owner).await {
            Err(OrderSimulationError::Reverted { cause, .. }) => *cause,
            Err(err) => panic!("simulation failed to run: {err:?}"),
            Ok(_) => panic!("simulation passed"),
        }
    }
}

#[tokio::test]
#[ignore]
async fn local_node_unsettleable_order_rejected() {
    run_test(unsettleable_order_rejected).await;
}

/// The orderbook rejects orders whose settlement reverts, even if their
/// signature and sell token transfer are fine. Here the receiver can't accept
/// the native ETH payout.
async fn unsettleable_order_rejected(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(10u64.eth()).await;
    let [trader] = onchain.make_accounts(1u64.eth()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;

    let sell_amount = 1u64.eth();
    token.mint(trader.address(), sell_amount).await;
    token
        .approve(onchain.contracts().allowance, sell_amount)
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    let services = Services::new(&onchain).await;
    services.start_protocol(solver).await;

    // The token contract has no `receive` function, so paying out ETH to it
    // reverts.
    let order = OrderCreation {
        sell_token: *token.address(),
        buy_token: BUY_ETH_ADDRESS,
        sell_amount,
        buy_amount: 0.5.eth(),
        kind: OrderKind::Sell,
        receiver: (*token.address()).into(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let (status, body) = services.create_order(&order).await.unwrap_err();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("OrderSimulationFailed"), "{body}");
    assert!(body.contains("PayoutFailed: "), "{body}");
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
