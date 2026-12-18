use {
    ::alloy::{
        primitives::{Address, keccak256},
        providers::{
            Provider,
            ext::{AnvilApi, ImpersonateConfig},
        },
        signers::SignerSync,
        sol,
        sol_types::{Eip712Domain, SolStruct, SolValue},
    },
    app_data::AppDataHash,
    contracts::BasicAuthWrapper,
    e2e::setup::*,
    model::{
        order::{OrderCreation, OrderCreationAppData, OrderData, OrderKind, OrderStatus},
        signature::Signature,
    },
    number::units::EthUnit,
    reqwest::StatusCode,
    serde_json::json,
    shared::web3::Web3,
};

sol! {
    /// The params `BasicAuthWrapper` expects after the auth wrapper prefix.
    struct WrapperParams {
        address target;
        uint128 amount;
        string label;
    }

    /// The envelope an auth wrapper order's appData commits to: the app-data
    /// document without the wrapper's entry and the wrapper's params.
    struct WrapperAndAppData {
        bytes32 nestedAppData;
        WrapperParams wrapperData;
    }

    /// The order the trader signs for the wrapper: a CoW order whose appData
    /// is typed as the envelope, so wallets show the wrapper's params.
    struct Order {
        address sellToken;
        address buyToken;
        address receiver;
        uint256 sellAmount;
        uint256 buyAmount;
        uint32 validTo;
        WrapperAndAppData wrapperAndAppData;
        uint256 feeAmount;
        string kind;
        bool partiallyFillable;
        string sellTokenBalance;
        string buyTokenBalance;
    }
}

#[tokio::test]
#[ignore]
async fn local_node_auth_wrapper_order() {
    run_test(auth_wrapper_order).await;
}

/// An order whose owner is an auth wrapper settles through that wrapper.
///
/// The order's on-chain appData is the wrapper's envelope hash, which commits
/// to the app-data document without the wrapper's entry and to the wrapper's
/// params. The trader authorizes the order by signing the wrapper's order
/// digest; that signature travels in the wrapper data, and the settlement
/// checks the order with EIP-1271 against the wrapper.
async fn auth_wrapper_order(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(1u64.eth()).await;
    let [trader, impostor] = onchain.make_accounts(1u64.eth()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(100_000u64.eth(), 100_000u64.eth())
        .await;
    let weth = onchain.contracts().weth.clone();

    let wrapper = BasicAuthWrapper::Instance::deploy(
        web3.provider.clone(),
        *onchain.contracts().gp_settlement.address(),
    )
    .await
    .unwrap();
    // Wrappers call `settle`, so they must be allow-listed solvers.
    onchain.set_solver_allowed(*wrapper.address(), true).await;

    // The wrapper is the order owner, so the settlement pulls the sell tokens
    // from it. `BasicAuthWrapper` doesn't move the trader's funds itself, so
    // fund it directly and approve the vault relayer on its behalf.
    token.mint(*wrapper.address(), 10u64.eth()).await;
    web3.provider
        .anvil_send_impersonated_transaction_with_config(
            token
                .approve(onchain.contracts().allowance, 10u64.eth())
                .from(*wrapper.address())
                .into_transaction_request(),
            ImpersonateConfig {
                fund_amount: Some(1u64.eth()),
                stop_impersonate: true,
            },
        )
        .await
        .unwrap()
        .watch()
        .await
        .unwrap();

    // The wrapper only accepts an order's EIP-1271 signature within its own
    // `wrappedSettle` call, so the standalone signature check at order
    // creation fails. The order creation simulation runs the wrapper and
    // decides instead.
    let services = Services::new(&onchain).await;
    services.start_protocol(solver).await;

    // The app-data document without the wrapper's entry, serialized
    // canonically (sorted keys, no whitespace), as clients have to.
    let nested_document = r#"{"appCode":"e2e-auth-wrapper","metadata":{},"version":"1.1.0"}"#;
    let wrapper_params = WrapperParams {
        target: trader.address(),
        amount: 42,
        label: "e2e".to_string(),
    };
    let params = wrapper_params.abi_encode();

    let order_template = OrderCreation {
        sell_token: *token.address(),
        sell_amount: 5u64.eth(),
        buy_token: *weth.address(),
        buy_amount: 3u64.eth(),
        receiver: trader.address().into(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        kind: OrderKind::Sell,
        from: Some(*wrapper.address()),
        signature: Signature::Eip1271(Vec::new()),
        ..Default::default()
    };
    let wrapper_order = Order {
        sellToken: order_template.sell_token,
        buyToken: order_template.buy_token,
        receiver: trader.address(),
        sellAmount: order_template.sell_amount,
        buyAmount: order_template.buy_amount,
        validTo: order_template.valid_to,
        wrapperAndAppData: WrapperAndAppData {
            nestedAppData: keccak256(nested_document),
            wrapperData: wrapper_params,
        },
        feeAmount: order_template.fee_amount,
        kind: "sell".to_string(),
        partiallyFillable: false,
        sellTokenBalance: "erc20".to_string(),
        buyTokenBalance: "erc20".to_string(),
    };
    let envelope = AppDataHash(wrapper_order.wrapperAndAppData.eip712_hash_struct().0);
    let order_data = OrderData {
        app_data: envelope,
        ..order_template.data()
    };
    // The wrapper data embeds the order EIP-712 encoded. Encoded like that,
    // it's also exactly the order the settlement gets.
    let encoded_order = wrapper_order.eip712_encode_data();
    assert_eq!(
        keccak256([OrderData::TYPE_HASH.as_slice(), &encoded_order].concat()),
        order_data.hash_struct(),
    );

    // Signed the way a wallet would with `eth_signTypedData_v4`, using the
    // domain the wrapper reports (EIP-5267).
    let domain = wrapper.eip712Domain().call().await.unwrap();
    let domain = Eip712Domain::new(
        Some(domain.name.into()),
        Some(domain.version.into()),
        Some(domain.chainId),
        Some(domain.verifyingContract),
        None,
    );
    let wrapper_order_digest = wrapper_order.eip712_signing_hash(&domain);
    let sign = |account: &TestAccount| {
        account
            .signer
            .sign_hash_sync(&wrapper_order_digest)
            .unwrap()
            .as_bytes()
    };
    let trader_signature = sign(&trader);

    let wrapper_data = |signature: &[u8], params: &[u8]| {
        [
            keccak256(nested_document).as_slice(),
            &encoded_order,
            signature,
            params,
        ]
        .concat()
    };
    wrapper
        .validateWrapperData(wrapper_data(&trader_signature, &params).into())
        .call()
        .await
        .unwrap();
    let wrapper_entry = |wrapper: Address, data: &[u8]| {
        json!({
            "address": wrapper,
            "data": ::alloy::primitives::hex::encode_prefixed(data),
            "isOmittable": false,
        })
    };
    let app_data_document = |app_code: &str, wrapper_entry: serde_json::Value| {
        json!({
            "appCode": app_code,
            "metadata": { "wrappers": [wrapper_entry] },
            "version": "1.1.0",
        })
        .to_string()
    };
    let valid_wrapper_data = wrapper_data(&trader_signature, &params);
    let full_app_data = app_data_document(
        "e2e-auth-wrapper",
        wrapper_entry(*wrapper.address(), &valid_wrapper_data),
    );

    // The orderbook only accepts the envelope as the order's appData if a
    // trusted wrapper vouches for it, for the document solvers get.
    let rejected_envelope = async |full: String| {
        let order = OrderCreation {
            app_data: OrderCreationAppData::Both {
                full,
                expected: envelope,
            },
            ..order_template.clone()
        };
        let (status, body) = services.create_order(&order).await.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("AppDataHashMismatch"), "{body}");
    };
    // Params other than the ones the envelope commits to make the wrapper
    // compute a different envelope.
    let tampered_params = WrapperParams {
        target: trader.address(),
        amount: 43,
        label: "e2e".to_string(),
    }
    .abi_encode();
    rejected_envelope(app_data_document(
        "e2e-auth-wrapper",
        wrapper_entry(
            *wrapper.address(),
            &wrapper_data(&trader_signature, &tampered_params),
        ),
    ))
    .await;
    // Anyone can deploy a wrapper computing the same envelope, but only
    // allow-listed ones are trusted.
    let untrusted_wrapper = BasicAuthWrapper::Instance::deploy(
        web3.provider.clone(),
        *onchain.contracts().gp_settlement.address(),
    )
    .await
    .unwrap();
    rejected_envelope(app_data_document(
        "e2e-auth-wrapper",
        wrapper_entry(*untrusted_wrapper.address(), &valid_wrapper_data),
    ))
    .await;
    // The wrapper data commits to a different document than the one solvers
    // get.
    rejected_envelope(app_data_document(
        "e2e-other-app",
        wrapper_entry(*wrapper.address(), &valid_wrapper_data),
    ))
    .await;
    // Too short for the auth wrapper data layout.
    rejected_envelope(app_data_document(
        "e2e-auth-wrapper",
        wrapper_entry(*wrapper.address(), &valid_wrapper_data[..480]),
    ))
    .await;
    // Solvers may drop omittable wrappers, and the envelope doesn't cover the
    // flag.
    let mut omittable_entry = wrapper_entry(*wrapper.address(), &valid_wrapper_data);
    omittable_entry["isOmittable"] = true.into();
    rejected_envelope(app_data_document("e2e-auth-wrapper", omittable_entry)).await;

    // Only the params' `target` may authorize the order. The orderbook can't
    // tell from the app data, but the wrapper refuses to settle it, so the
    // order creation simulation rejects it.
    let unauthorized_order = OrderCreation {
        app_data: OrderCreationAppData::Both {
            full: app_data_document(
                "e2e-auth-wrapper",
                wrapper_entry(*wrapper.address(), &wrapper_data(&sign(&impostor), &params)),
            ),
            expected: envelope,
        },
        ..order_template.clone()
    };
    let (status, body) = services
        .create_order(&unauthorized_order)
        .await
        .unwrap_err();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("WrapperSetupFailed"), "{body}");

    let order = OrderCreation {
        app_data: OrderCreationAppData::Both {
            full: full_app_data.clone(),
            expected: envelope,
        },
        ..order_template
    };
    let order_uid = services.create_order(&order).await.unwrap();
    assert_eq!(
        order_uid,
        order_data.uid(&onchain.contracts().domain_separator, *wrapper.address())
    );

    let created_order = services.get_order(&order_uid).await.unwrap();
    assert_eq!(created_order.data.app_data, envelope);
    assert_eq!(created_order.metadata.owner, *wrapper.address());
    assert_eq!(
        services.get_app_data(envelope).await.unwrap(),
        full_app_data
    );

    tracing::info!("Waiting for the order to settle.");
    wait_for_condition(TIMEOUT, || async {
        onchain.mint_block().await;
        let order = services.get_order(&order_uid).await.unwrap();
        order.metadata.status == OrderStatus::Fulfilled
    })
    .await
    .unwrap();

    assert!(weth.balanceOf(trader.address()).call().await.unwrap() >= 3u64.eth());

    wait_for_condition(TIMEOUT, || async {
        !services.get_trades(&order_uid).await.unwrap().is_empty()
    })
    .await
    .unwrap();
    let tx_hash = services.get_trades(&order_uid).await.unwrap()[0]
        .tx_hash
        .unwrap();
    let receipt = web3
        .provider
        .get_transaction_receipt(tx_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.to, Some(*wrapper.address()));

    // `BasicAuthWrapper` emits the params only after it verified the trader's
    // authorization.
    let authed = receipt
        .inner
        .logs()
        .iter()
        .filter(|log| log.address() == *wrapper.address())
        .find_map(|log| {
            log.log_decode::<BasicAuthWrapper::BasicAuthWrapper::AuthedData>()
                .ok()
        })
        .expect("wrapper emitted no AuthedData event");
    assert_eq!(authed.inner.amount, 42);
    assert_eq!(authed.inner.message, "Trusted data! e2e");
}
