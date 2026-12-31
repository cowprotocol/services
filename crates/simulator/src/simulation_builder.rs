use {
    crate::{encoding::WrapperCall, report, tenderly},
    alloy_eips::BlockId,
    alloy_primitives::{Address, B256, Bytes, U256, address, b256, keccak256},
    alloy_provider::{DynProvider, Provider, ext::DebugApi},
    alloy_rpc_types::{
        AccessListResult,
        BlockOverrides,
        TransactionRequest,
        state::{AccountOverride, StateOverride},
        trace::geth::{CallConfig, GethDebugTracingCallOptions, GethDebugTracingOptions},
    },
    alloy_sol_types::SolCall,
    alloy_transport::RpcError,
    anyhow::{Context as AnyhowContext, Result},
    balance_overrides::StateOverriding,
    ethrpc::block_stream::CurrentBlockWatcher,
    model::{
        DomainSeparator,
        interaction::InteractionData,
        order::{OrderData, OrderUid},
        signature::{Signature, SigningScheme},
    },
    std::sync::Arc,
};

/// Holds the settlement contract and its authenticator address, and acts as a
/// factory for [`SimulationBuilder`] instances that are pre-configured with
/// these values.
#[derive(Clone)]
pub struct SettlementSimulator(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub(crate) settlement: contracts::GPv2Settlement::Instance,
    pub(crate) authenticator: Address,
    pub(crate) vault_relayer: Address,
    pub(crate) flash_loan_router: Address,
    pub(crate) hooks_trampoline: Address,
    pub(crate) native_token: Address,
    pub(crate) max_gas_limit: u64,
    pub(crate) state_overrides: Arc<dyn StateOverriding>,
    pub(crate) provider: DynProvider,
    pub(crate) domain_separator: DomainSeparator,
    pub(crate) chain_id: u64,
    pub(crate) current_block: CurrentBlockWatcher,
    pub(crate) tenderly: Option<Arc<dyn tenderly::Api>>,
    pub(crate) simulation_overrides: Option<crate::state_override_stream::SimulationOverrides>,
}

impl SettlementSimulator {
    #[expect(clippy::too_many_arguments)]
    pub async fn new(
        settlement: contracts::GPv2Settlement::Instance,
        flash_loan_router: Address,
        hooks_trampoline: Address,
        native_token: Address,
        max_gas_limit: u64,
        state_overrides: Arc<dyn StateOverriding>,
        current_block: CurrentBlockWatcher,
        tenderly: Option<Arc<dyn tenderly::Api>>,
        simulation_overrides: Option<crate::state_override_stream::SimulationOverrides>,
    ) -> Result<Self> {
        let authenticator = settlement.authenticator().call().await?;
        let vault_relayer = Address(settlement.vaultRelayer().call().await?.0);
        let domain_separator = DomainSeparator(settlement.domainSeparator().call().await?.0);
        let provider = settlement.provider().clone();
        let chain_id = provider.get_chain_id().await?;
        Ok(Self(Arc::new(Inner {
            settlement,
            authenticator,
            vault_relayer,
            flash_loan_router,
            hooks_trampoline,
            native_token,
            max_gas_limit,
            state_overrides,
            provider,
            domain_separator,
            chain_id,
            current_block,
            tenderly,
            simulation_overrides,
        })))
    }

    pub fn native_token(&self) -> Address {
        self.0.native_token
    }

    pub fn max_gas_limit(&self) -> u64 {
        self.0.max_gas_limit
    }

    pub fn provider(&self) -> DynProvider {
        self.0.provider.clone()
    }

    /// Gas price for simulations. Nodes default `eth_call`s without one to 0
    /// and some sneaky tokens detect that to behave differently than they would
    /// on-chain. Doubling the base fee leaves headroom in case it moved on
    /// since we last saw a block; otherwise nodes reject the call for
    /// having a fee cap below the base fee.
    pub fn simulation_gas_price(&self) -> u128 {
        let base_fee = self.0.current_block.borrow().base_fee;
        let gas_price = u128::from(base_fee) * 2;
        // on some networks (e.g. BNB) the block reports a base fee of 0 which
        // effectively disables this security measure. That's why we always
        // return a gas price of at least 1 here.
        gas_price.max(1)
    }

    pub fn settlement_address(&self) -> Address {
        *self.0.settlement.address()
    }

    pub fn authenticator_address(&self) -> Address {
        self.0.authenticator
    }

    pub fn vault_relayer_address(&self) -> Address {
        self.0.vault_relayer
    }

    pub fn tenderly(&self) -> Option<Arc<dyn tenderly::Api>> {
        self.0.tenderly.clone()
    }

    pub fn new_simulation_builder(&self) -> SimulationBuilder {
        SimulationBuilder {
            simulator: self.clone(),
            orders: vec![],
            pre_interactions: vec![],
            main_interactions: vec![],
            post_interactions: vec![],
            wrapper: WrapperConfig::NoWrapper,
            solver: None,
            auction_id: None,
            account_override_requests: vec![],
            provide_buy_tokens: false,
            presign_orders: false,
            access_lists: None,
            block: Block::Latest,
        }
    }

    pub fn domain_separator(&self) -> DomainSeparator {
        self.0.domain_separator
    }
}

/// Which block to simulate against.
pub enum Block {
    /// Use the current head block from the block stream, pinning the
    /// simulation to a concrete number at build time.
    Latest,
    Number(u64),
}

/// Assembles a GPv2 settlement call for simulation purposes.
///
/// Call [`SimulationBuilder::build`] when done to produce a [`SettlementCall`].
pub struct SimulationBuilder {
    pub(crate) orders: Vec<Order>,
    pub(crate) pre_interactions: Vec<InteractionData>,
    pub(crate) main_interactions: Vec<InteractionData>,
    pub(crate) post_interactions: Vec<InteractionData>,
    pub(crate) wrapper: WrapperConfig,
    pub(crate) solver: Option<Solver>,
    pub(crate) auction_id: Option<i64>,
    pub(crate) simulator: SettlementSimulator,
    pub(crate) account_override_requests: Vec<AccountOverrideRequest>,
    pub(crate) provide_buy_tokens: bool,
    pub(crate) presign_orders: bool,
    pub(crate) access_lists: Option<AccessLists>,
    pub(crate) block: Block,
}

impl SimulationBuilder {
    pub fn with_orders(mut self, orders: impl IntoIterator<Item = Order>) -> Self {
        self.orders = orders.into_iter().collect();
        self
    }

    pub fn append_pre_interactions(
        mut self,
        interactions: impl IntoIterator<Item = InteractionData>,
    ) -> Self {
        self.pre_interactions.extend(interactions);
        self
    }

    pub fn append_main_interactions(
        mut self,
        interactions: impl IntoIterator<Item = InteractionData>,
    ) -> Self {
        self.main_interactions.extend(interactions);
        self
    }

    pub fn append_post_interactions(
        mut self,
        interactions: impl IntoIterator<Item = InteractionData>,
    ) -> Self {
        self.post_interactions.extend(interactions);
        self
    }

    pub fn with_wrapper(mut self, wrapper: WrapperConfig) -> Self {
        self.wrapper = wrapper;
        self
    }

    pub fn from_solver(mut self, solver: Solver) -> Self {
        self.solver = Some(solver);
        self
    }

    pub fn with_auction_id(mut self, id: i64) -> Self {
        self.auction_id = Some(id);
        self
    }

    pub fn at_block(mut self, block: Block) -> Self {
        self.block = block;
        self
    }

    /// Parses the app data JSON and configures the builder accordingly:
    /// - Pre/post hooks are encoded as interactions via the [`HooksTrampoline`]
    /// - Flashloan/wrapper fields set the [`WrapperConfig`].
    pub fn parameters_from_app_data(mut self, app_data: &str) -> Result<Self, BuildError> {
        let protocol = app_data::parse(app_data.as_bytes()).map_err(BuildError::AppDataParse)?;

        self.pre_interactions
            .extend(self.encode_hooks(&protocol.hooks.pre));
        self.post_interactions
            .extend(self.encode_hooks(&protocol.hooks.post));

        match (protocol.wrappers.is_empty(), protocol.flashloan) {
            (false, Some(_)) => return Err(BuildError::FlashloanWrappersIncompatible),
            (false, None) => {
                let mut wrapper_calls = Vec::with_capacity(protocol.wrappers.len());
                for w in protocol.wrappers {
                    // TODO: REMOVE THIS HACK!
                    // Unconditionally add state override for euler
                    // compatibility. If this state override
                    // gets added to calls that don't need it
                    // it will not interfere with the simulation.
                    self.account_override_requests
                        .extend(compute_euler_override(&w));

                    wrapper_calls.push(WrapperCall {
                        address: w.address,
                        data: w.data.into(),
                    });
                }
                self.wrapper = WrapperConfig::Custom(wrapper_calls);
            }
            (true, Some(flashloan)) => {
                self.wrapper = WrapperConfig::Flashloan(vec![FlashloanRequest {
                    amount: flashloan.amount,
                    borrower: flashloan.protocol_adapter,
                    lender: flashloan.liquidity_provider,
                    token: flashloan.token,
                }]);
            }
            (true, None) => {}
        }

        Ok(self)
    }

    /// Generates 1 interaction executing the given hooks via the trampoline
    /// contract since executing hooks directly from the settlement contract
    /// context would give them elevated privileges that put funds at risk.
    fn encode_hooks(&self, hooks: &[app_data::Hook]) -> Option<InteractionData> {
        if hooks.is_empty() {
            return None;
        }
        Some(InteractionData {
            target: self.simulator.0.hooks_trampoline,
            value: U256::ZERO,
            call_data: contracts::HooksTrampoline::HooksTrampoline::executeCall {
                hooks: hooks
                    .iter()
                    .map(|h| contracts::HooksTrampoline::HooksTrampoline::Hook {
                        target: h.target,
                        callData: Bytes::copy_from_slice(&h.call_data),
                        gasLimit: U256::from(h.gas_limit),
                    })
                    .collect(),
            }
            .abi_encode(),
        })
    }

    /// Instructs the builder to override the settlement contract's buy-token
    /// balances so it can pay out every order. The exact amounts are derived
    /// from the clearing prices and executed amounts once
    /// [`build`](Self::build) is called.
    pub fn provide_sufficient_buy_tokens(mut self) -> Self {
        self.provide_buy_tokens = true;
        self
    }

    /// For every order with signature scheme presign the simulation will
    /// contains state overrides to provide the signatures.
    /// This is useful when you have to author an order on behalf of an account
    /// you don't control.
    pub fn presign_orders(mut self) -> Self {
        self.presign_orders = true;
        self
    }

    /// Simulates with access lists. They move the cost of cold state accesses
    /// out of the runtime cost into the transaction's upfront cost. Needed to
    /// not exceed solidity's gas stipend on ETH transfers to smart contracts
    /// or tightly budgeted hook gas limits.
    /// Computing them needs extra calls to `eth_createAccessList`.
    pub fn with_access_lists(mut self, access_lists: AccessLists) -> Self {
        self.access_lists = Some(access_lists);
        self
    }

    /// Queues [`AccountOverrideRequest`]s to be resolved and applied during
    /// [`build`](Self::build). Multiple requests may target the same address
    /// and will be applied on a best-effort basis (failure to compute balance
    /// overrides or conflicting state overrides will get logged but do not
    /// lead to an error).
    pub fn with_overrides(
        mut self,
        requests: impl IntoIterator<Item = AccountOverrideRequest>,
    ) -> Self {
        self.account_override_requests.extend(requests);
        self
    }

    /// Finishes the simulation struct based on the configuration thus far.
    pub async fn build(self) -> Result<EthCallInputs, BuildError> {
        // Forward to a helper function to split the boring repetitive builder
        // code from the non-trivial code that actually does the encoding.
        crate::encoding::finish_simulation_builder(self).await
    }

    /// Builds at head with optional paired state and block overrides for quote
    /// verification. Access list creation cannot override the EVM block.
    pub async fn build_for_quote(self) -> Result<EthCallInputs, BuildError> {
        if matches!(self.block, Block::Number(_)) {
            return self.build().await;
        }
        // Pin head explicitly to skip restamping in the regular builder.
        let head = self.simulator.0.current_block.borrow().number;
        let mut inputs = self.at_block(Block::Number(head)).build().await?;
        if let Some(stream) = &inputs.simulator.0.simulation_overrides
            && let Some((state, block)) = stream.quote_overrides(head)
        {
            // Discard the entire snapshot if even one storage slot conflicts.
            let mut merged = inputs.state_overrides.clone();
            for (account, state) in state {
                if let Err(err) =
                    crate::encoding::apply_account_override(&mut merged, account, state)
                {
                    tracing::warn!(?err, %account, "conflicting pAMM overrides, skipping snapshot");
                    return Ok(inputs);
                }
            }
            inputs.quote_overrides = Some((merged, block));
        }
        Ok(inputs)
    }
}

/// Euler is the only integration for now using wrappers and they have a
/// chicken and egg problem when quoting. They need a quote to know the
/// things they have to make the user sign to make the resulting order
/// work. But for the quote to be accurate we already need to have this
/// setup done.
/// To get around this we introduce this temporary hack of
/// assuming this is an euler wrapper and unconditionally setting up the
/// requirements using state overrides.
///
/// For that we need to write `U256::MAX` to this mapping which lives in
/// storage slot 24 of contract 0x0C9a3dd6b8F28529d72d7f9cE918D493519EE383:
/// mapping(bytes19 addressPrefix => mapping(address operator => uint256
/// operatorBitField)) internal operatorLookup;
fn compute_euler_override(wrapper: &app_data::WrapperCall) -> Vec<AccountOverrideRequest> {
    let mut overrides = vec![];

    let ethereum_vault_connector = address!("0x0C9a3dd6b8F28529d72d7f9cE918D493519EE383");
    let permission_value = B256::from([0xFF_u8; 32]);
    let slot_24 = B256::with_last_byte(24);
    let Some(address_prefix) = wrapper.data.get(0..32) else {
        return overrides;
    };
    let address_prefix: [u8; 32] = address_prefix.try_into().unwrap();

    let operator = wrapper.address;

    // Outer slot: keccak256(bytes19_address_prefix ++ slot_24)
    let outer_slot = {
        let mut buf = [0u8; 64];
        // take first 19 populated bytes from the padded address and write
        // them to the first 19 bytes of the buffer (to "cast" an
        // `address` to a `bytes19` mapping key).
        buf[0..19].copy_from_slice(&address_prefix[12..31]);
        buf[32..64].copy_from_slice(slot_24.as_slice());
        keccak256(buf)
    };
    // Final slot: keccak256(operator ++ outer_slot)
    let permission_slot = {
        let mut buf = [0u8; 64];
        buf[12..32].copy_from_slice(operator.as_slice());
        buf[32..64].copy_from_slice(outer_slot.as_slice());
        keccak256(buf)
    };

    overrides.push(AccountOverrideRequest::Custom {
        account: ethereum_vault_connector,
        state: AccountOverride::default().with_state_diff([(permission_slot, permission_value)]),
    });

    let (domain_separator, type_hash) = match wrapper.address {
        // open position wrapper
        x if x == address!("0x59684A689D4a1CAc0f0632F54ec8cDd42612D728") => (
            b256!("0x0af97cc7912b08e2bc78d17603f600b75eb0759236a4591930fc1e0192c042ff"),
            b256!("0x37458bde9202dec258a12cf2bc8b4ac302a61cf842bbe3a2bb921d968507d3bf"),
        ),
        // close position wrapper
        x if x == address!("0xa18c87849ef90190117ff1e1e8b4ace6dac7a54b") => (
            b256!("0xffa38a994108ca56910187ade1b200aca3f27ac295ac150bde63a9b5783af04f"),
            b256!("0x3cdbf47d3b4f755805c36069980ae18f367b382cf0593fa0378ad50c1c5d1fd8"),
        ),
        // collateral swap wrapper
        x if x == address!("0x175fbd01874e92c9b081f493371fefe009760a42") => (
            b256!("0xfac3fa57d73575d8f9df481fc13e23240d08bfc183e56bd289a69521402ab2dc"),
            b256!("0x82f0a6a70fe8cb4c350f918378cd06594e0307d840ad296019fa47d796428016"),
        ),
        _ => return Default::default(),
    };

    let Some(struct_hash_input) = wrapper
        .data
        .len()
        .checked_sub(64)
        .and_then(|offset| wrapper.data.get(..offset))
    else {
        return vec![];
    };

    let struct_hash = keccak256(
        type_hash
            .into_iter()
            .chain(struct_hash_input.iter().copied())
            .collect::<Vec<_>>(),
    );
    let map_key = keccak256(
        [0x19, 0x01]
            .into_iter()
            .chain(domain_separator)
            .chain(struct_hash)
            .collect::<Vec<_>>(),
    );

    // mapping(address => mapping(bytes32 => uint256)) public preApprovedHashes;
    let first_map_slot = {
        let mut buf = [0u8; 64];
        buf[0..32].copy_from_slice(address_prefix.as_slice());
        // nothing to copy since mapping lives at storage slot 0
        keccak256(buf)
    };

    let preapprove_hash_slot = {
        let mut buf = [0u8; 64];
        buf[0..32].copy_from_slice(map_key.as_slice());
        buf[32..64].copy_from_slice(first_map_slot.as_slice());
        keccak256(buf)
    };

    // keccak256("PreApprovedHashes.PreApproved")
    let preapprove_value =
        b256!("0xfdeb67b02819f1ab9c0e57355ac925e9fe35883f75ef41b364cd780799c5998a");

    overrides.push(AccountOverrideRequest::Custom {
        account: wrapper.address,
        state: AccountOverride::default()
            .with_state_diff([(preapprove_hash_slot, preapprove_value)]),
    });

    overrides
}

/// The output of [`SimulationBuilder::build`]: inputs ready to be passed to an
/// alloy provider for simulation.
pub struct EthCallInputs {
    pub from: Address,
    pub to: Address,
    pub calldata: Bytes,
    pub state_overrides: StateOverride,
    /// Full verification state paired with its EVM block. Other simulations
    /// use only `state_overrides` at `block`.
    pub quote_overrides: Option<(StateOverride, BlockOverrides)>,
    /// The access lists requested with
    /// [`SimulationBuilder::with_access_lists`].
    pub access_list: eth_domain_types::AccessList,
    pub simulator: SettlementSimulator,
    pub block: u64,
    pub failed_state_overrides: Vec<AccountOverrideRequest>,
}

impl EthCallInputs {
    pub fn as_transaction_request(&self) -> TransactionRequest {
        TransactionRequest {
            from: Some(self.from),
            to: Some(self.to.into()),
            input: self.calldata.clone().into(),
            gas: Some(self.simulator.0.max_gas_limit),
            access_list: self.optional_access_list().map(Into::into),
            ..Default::default()
        }
    }

    fn optional_access_list(&self) -> Option<eth_domain_types::AccessList> {
        (!self.access_list.is_empty()).then(|| self.access_list.clone())
    }

    /// Extends the access list with everything the simulated settlement
    /// touches. Keeps what it found so far on errors.
    pub(crate) async fn add_full_access_list(&mut self) -> anyhow::Result<()> {
        // Geth calls itself repeatedly with the access list found so far until
        // the list stops growing, so a single call returns the complete list.
        // Other nodes (e.g. reth, anvil) only trace the call once, so a hook
        // that runs out of gas without the access list stops the trace early.
        // Warming up what it touched so far lets the next call get further.
        const MAX_ROUNDS: usize = 5;

        for _ in 0..MAX_ROUNDS {
            let result: AccessListResult = self
                .simulator
                .0
                .provider
                .client()
                // `Provider::create_access_list()` doesn't support state overrides.
                .request(
                    "eth_createAccessList",
                    (
                        self.as_transaction_request(),
                        BlockId::number(self.block),
                        self.state_overrides.clone(),
                    ),
                )
                .await?;
            let extended = self.access_list.clone().merge(result.access_list.into());
            let grew = extended != self.access_list;
            self.access_list = extended;
            // The settlement might revert regardless of the access list.
            if result.error.is_none() || !grew {
                return Ok(());
            }
        }
        anyhow::bail!("access list might be incomplete after {MAX_ROUNDS} rounds")
    }

    /// Runs the generated simulation using an `eth_call` and returns the
    /// response bytes if there are any.
    pub async fn simulate(&self) -> Result<Bytes, RpcError<alloy_transport::TransportErrorKind>> {
        self.simulator
            .0
            .provider
            .clone()
            .call(self.as_transaction_request())
            .overrides(self.state_overrides.clone())
            .block(self.block.into())
            .await
    }

    /// Runs the simulation together with a call tracer. Afterwards the call
    /// trace gets analyzed to generate a high level report of the simulation
    /// with information to help the caller understand what went wrong during
    /// the simulation.
    pub async fn simulation_report(
        &self,
    ) -> Result<report::SimulationReport, RpcError<alloy_transport::TransportErrorKind>> {
        let trace_options = GethDebugTracingCallOptions::default()
            .with_tracing_options(GethDebugTracingOptions::call_tracer(CallConfig::default()))
            .with_state_overrides(self.state_overrides.clone());
        let trace = self
            .simulator
            .0
            .provider
            .clone()
            .debug_trace_call_callframe(
                self.as_transaction_request(),
                self.block.into(),
                trace_options,
            )
            .await?;

        let context = report::Context {
            settlement: self.simulator.0.settlement.address(),
            vault_relayer: &self.simulator.0.vault_relayer,
            trampoline: &self.simulator.0.hooks_trampoline,
        };
        Ok(report::generate_settlement_report(context, trace))
    }

    /// Same as [`EthCallInputs::simulate`] but also generates a tenderly
    /// request in case one wants to re-simulate with tenderly. If tenderly
    /// credentials are configured this even generates a shareable link for
    /// the simulation.
    pub async fn simulate_with_tenderly_report(self) -> Result<TenderlyReport, anyhow::Error> {
        let tenderly_request = self
            .to_tenderly_request()
            .context("failed to convert to tenderly request")?;

        let tenderly_url = if let Some(api) = &self.simulator.0.tenderly {
            api.simulate_and_share(tenderly_request.clone())
                .await
                .inspect_err(|err| tracing::warn!(?err, "failed to simulate via tenderly"))
                .ok()
        } else {
            None
        };

        Ok(TenderlyReport {
            tenderly_request,
            tenderly_url,
            error: self.simulate().await.err().map(|err| err.to_string()),
        })
    }

    /// Converts the simulation into a request that can be simulated with
    /// tenderly.
    pub fn to_tenderly_request(&self) -> Result<tenderly::dto::Request, ConversionError> {
        Ok(tenderly::dto::Request {
            // By default, tenderly simulates the given transaction as if it
            // happened somewhere in the given block number, while nodes
            // simulate the transaction as if it happened at the very end of the
            // given block. This could be achieved in tenderly with
            // `transaction_index: -1` but this is extremely costly to
            // simulate which is why we craft the request to simulate the tx on
            // the very first index of the **next** block. In practice the
            // different will be that tenderly's simulation will already use the
            // block number and timestamp of the **next** block that would be
            // mined which is arguably more correct than the original
            // simulation.
            block_number: Some(self.block + 1),
            transaction_index: Some(0),
            network_id: self.simulator.0.chain_id.to_string(),
            from: self.from,
            to: self.to,
            input: self.calldata.to_vec(),
            gas: Some(self.simulator.0.max_gas_limit),
            value: None,
            simulation_type: Some(tenderly::dto::SimulationType::Full),
            state_objects: Some(
                self.state_overrides
                    .iter()
                    .map(|(key, value)| {
                        Ok((
                            *key,
                            tenderly::dto::StateObject::try_from(value.clone())
                                .map_err(|_| ConversionError::StateOverrides)?,
                        ))
                    })
                    .collect::<Result<_, ConversionError>>()?,
            ),
            access_list: self.optional_access_list().map(Into::into),
            save: Some(true),
            gas_price: None,
            save_if_fails: Some(true),
            generate_access_list: None,
        })
    }
}

/// The result of Order simulation, contains the error (if any)
/// and full Tenderly API request that can be used to resimulate
/// and debug using Tenderly
#[derive(Clone, Debug)]
pub struct TenderlyReport {
    /// Full request object that can be used directly with the Tenderly API
    pub tenderly_request: tenderly::dto::Request,
    /// Shared Tenderly simulation URL for debugging in the dashboard
    pub tenderly_url: Option<String>,
    /// Any error that might have been reported during order simulation
    pub error: Option<String>,
}

pub enum Solver {
    /// Simulation assumes this is an actual solver so no state overrides will
    /// be applied to allow list it explicitly.
    /// If you need a very specific solver setup for your simulation consider
    /// using this and explicitly adding the necessary
    /// [`AccountOverrideRequest`]s using with
    /// [`SimulationBuilder::with_overrides()`].
    OriginUnaltered(Address),
    /// A fake solver for simulation. Uses the provided address or generates a
    /// random one. The simulation builder will automatically set the required
    /// state overrides to give it enough ETH and allow list it as a solver.
    Fake(Option<Address>),
}

/// How much of an order should be filled during simulation.
pub enum ExecutionAmount {
    /// Fill the full order amount (sell_amount for sell orders, buy_amount for
    /// buy orders), ignoring any on-chain filled state.
    Full,
    /// Fill whatever is still remaining on-chain (queries the settlement
    /// contract for the already-filled amount and subtracts it). Building the
    /// simulation will throw an error if the RPC call to fetch the current fill
    /// state fails.
    Remaining,
    /// Use an explicit fill amount.
    Explicit(U256),
}

/// How clearing prices are determined for the encoded settlement.
pub enum PriceEncoding {
    /// Derive clearing prices directly from the order's limit price.
    ///
    /// Sets `price[sell_token] = buy_amount` and `price[buy_token] =
    /// sell_amount`, exactly satisfying the order's limit with no surplus.
    LimitPrice,
    /// Explicit clearing prices for the order's sell and buy token. Use this
    /// when the prices differ from the order's limit — e.g. in trade
    /// verification where the order amounts are set to always pass the limit
    /// check and the solver's quoted prices are supplied separately.
    Custom { sell_price: U256, buy_price: U256 },
}

/// A simulator-specific order that bundles the data needed to encode a trade.
///
/// Construct with [`Order::new`] and add optional fields via the builder
/// methods. Defaults to the [`PreSign`] signing scheme as that is the easiest
/// to fake during simulations. Note that [`SimulationBuilder::presign_orders`]
/// needs to be called to generate the required state overrides to set the
/// pre-signature.
pub struct Order {
    pub(crate) data: OrderData,
    pub(crate) owner: Address,
    pub(crate) signature: Signature,
    pub(crate) executed_amount: ExecutionAmount,
    pub(crate) price_encoding: PriceEncoding,
}

impl Order {
    pub fn new(data: OrderData) -> Self {
        Self {
            data,
            owner: Address::ZERO,
            signature: Signature::default_with(SigningScheme::PreSign),
            executed_amount: ExecutionAmount::Remaining,
            price_encoding: PriceEncoding::LimitPrice,
        }
    }

    pub fn with_signature(mut self, owner: Address, signature: Signature) -> Self {
        self.owner = owner;
        self.signature = signature;
        self
    }

    pub fn fill_at(mut self, execution: ExecutionAmount, price: PriceEncoding) -> Self {
        self.executed_amount = execution;
        self.price_encoding = price;
        self
    }
}

/// Which access lists [`SimulationBuilder::with_access_lists`] computes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessLists {
    /// Lets smart contract wallets receive native ETH payouts within the 2300
    /// gas stipend, like the access lists the driver submits with.
    EthTransfers,
    /// Tries to cover everything the settlement touches. Falls back to
    /// [`AccessLists::EthTransfers`] if computing it fails without finding
    /// anything, e.g. because the node doesn't support state overrides for
    /// `eth_createAccessList` (Avalanche).
    Full,
}

/// Configuration for wrapping the settlement in a flashloan or custom wrapper
/// contract chain.
pub enum WrapperConfig {
    Flashloan(Vec<FlashloanRequest>),
    Custom(Vec<WrapperCall>),
    NoWrapper,
}

pub struct FlashloanRequest {
    pub amount: U256,
    pub borrower: Address,
    pub lender: Address,
    pub token: Address,
}

#[derive(Debug)]
pub enum AccountOverrideRequest {
    /// Gives the address a huge amount of ETH.
    SufficientEthBalance(Address),
    /// Allowlists an address as a solver to let it settle orders.
    AuthenticateAsSolver(Address),
    /// Computes necessary state overrides for the requested balance.
    Balance {
        holder: Address,
        token: Address,
        amount: U256,
    },
    /// Deploys the provided code at the requested address.
    Code { account: Address, code: Bytes },
    /// Allows to build fully custom overrides for the most exotic use cases.
    Custom {
        account: Address,
        state: AccountOverride,
    },
    /// Sets the given Erc20 token approval.
    Approval {
        owner: Address,
        token: Address,
        spender: Address,
        amount: U256,
    },
    /// Pre-signs the given order such that the pre-sign signature check passes.
    PreSignature(OrderUid),
}

/// Error returned when a built eth_call simulation could not be converted
/// into a tenderly simulation request.
#[derive(Debug, thiserror::Error)]
pub enum ConversionError {
    #[error("could not convert state overrides")]
    StateOverrides,
}

/// Error returned when data needed to build the final simulation was missing,
/// incompatible, or could not be computed ad-hoc.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("no order was added")]
    NoOrder,
    #[error("no solver was set")]
    NoSolver,
    #[error("failed to query filled amount from settlement contract: {0}")]
    FilledAmountQuery(#[from] anyhow::Error),
    #[error("failed to parse app data: {0}")]
    AppDataParse(#[from] serde_json::Error),
    #[error("both wrappers and flashloans cannot be encoded in the same settlement")]
    FlashloanWrappersIncompatible,
}

/// Error returned when two [`AccountOverride`]s set the same field for the same
/// address and cannot be merged.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MergeConflict {
    #[error("both overrides set the ETH balance")]
    Balance,
    #[error("both overrides set the nonce")]
    Nonce,
    #[error("both overrides set the contract code")]
    Code,
    #[error("both overrides replace the full storage state")]
    State,
    #[error("overrides use incompatible storage strategies (state vs state_diff)")]
    StateAndStateDiff,
    #[error("both overrides write storage slot {0}")]
    StateDiffSlot(B256),
}
