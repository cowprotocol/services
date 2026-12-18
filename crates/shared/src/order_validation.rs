use {
    crate::{
        fee_engine::FeeEngineVolumeFees,
        order_creation_simulation::{
            OrderSimulating,
            OrderSimulationError,
            RevertCause,
            SimulationSuccess,
        },
        order_quoting::{
            AdditionalCost,
            CalculateQuoteError,
            OrderQuoting,
            Quote,
            QuoteParameters,
            QuoteSearchParameters,
        },
    },
    account_balances::{self, BalanceFetching, TransferSimulationError},
    alloy::{
        primitives::{Address, B256, U256},
        sol_types::{Revert, SolError},
    },
    anyhow::{Result, anyhow},
    app_data::{AppDataHash, ExecutionMode, Hook, Hooks, ValidatedAppData, Validator},
    async_trait::async_trait,
    balance_overrides::BalanceOverrideRequest,
    configs::canonical_batch::CanonicalBatchInterval,
    contracts::{BasicAuthWrapper, HooksTrampoline, WETH9},
    eth_domain_types::Receiver,
    futures::future::OptionFuture,
    model::{
        DomainSeparator,
        interaction::InteractionData,
        order::{
            AppdataFromMismatch,
            BUY_ETH_ADDRESS,
            BuyTokenDestination,
            Interactions,
            Order,
            OrderCreation,
            OrderCreationAppData,
            OrderData,
            OrderKind,
            OrderMetadata,
            OrderUid,
            SellTokenSource,
            VerificationError,
        },
        quote::{OrderQuoteSide, PriceQuality, QuoteSigningScheme, SellAmount},
        signature::{self, Signature, SigningScheme, hashed_eip712_message},
        time,
    },
    price_estimation::{PriceEstimationError, Verification},
    signature_validator::{SignatureCheck, SignatureValidating, SignatureValidationError},
    std::{
        collections::HashSet,
        sync::Arc,
        time::{Duration, Instant},
    },
    token_info::DenyListedTokens,
    tracing::instrument,
};

/// Order simulation paired with the EIP-1271 signature and transfer checks.
/// Disagreements between the signature check and the simulation are logged.
/// The simulation decides about flashloan orders from an allowlisted lender,
/// or about every order if `authoritative` (see [`decide_by_simulation`]).
/// The legacy checks decide about the rest.
#[derive(Clone)]
pub struct OrderSimulator {
    pub simulator: Arc<dyn OrderSimulating>,
    pub timeout: Duration,
    /// Flashloan lenders whose orders the simulation decides about.
    // TODO(jmg-duarte): checks must be fully migrated or the configuration should be reworked
    pub ignore_legacy_checks_for_lenders: HashSet<Address>,
    /// Whether the simulation decides about every order.
    pub authoritative: bool,
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "onchain_orders")]
struct Metrics {
    /// Wall-clock time of a single order simulation, labelled by outcome.
    #[metric(
        labels("outcome"),
        buckets(0.05, 0.1, 0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0)
    )]
    duration_seconds: prometheus::HistogramVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Self::instance(observe::metrics::get_storage_registry()).unwrap()
    }
}

impl OrderSimulator {
    pub async fn simulate_with_timeout(
        &self,
        order: &Order,
        full_app_data: &str,
        full_balance_check: bool,
    ) -> Result<SimulationSuccess, OrderSimulationError> {
        let start = Instant::now();
        let (outcome, result) = match tokio::time::timeout(
            self.timeout,
            self.simulator
                .simulate(order, full_app_data, full_balance_check),
        )
        .await
        {
            Ok(Ok(r)) => ("ok", Ok(r)),
            Ok(r @ Err(OrderSimulationError::Reverted { .. })) => ("reverted", r),
            Ok(r @ Err(OrderSimulationError::Infra(_))) => ("infra", r),
            Err(_) => (
                "timeout",
                Err(OrderSimulationError::Infra(anyhow!(
                    "order simulation timeout"
                ))),
            ),
        };

        Metrics::get()
            .duration_seconds
            .with_label_values(&[outcome])
            .observe(start.elapsed().as_secs_f64());

        result
    }

    /// Whether the simulation instead of the legacy checks decides about this
    /// order: always if `authoritative`, otherwise only for orders carrying a
    /// flashloan hint from an allowlisted lender.
    fn ignores_legacy_checks_for(&self, app_data: &ValidatedAppData) -> bool {
        self.authoritative
            || app_data.protocol.flashloan.as_ref().is_some_and(|loan| {
                self.ignore_legacy_checks_for_lenders
                    .contains(&loan.liquidity_provider)
            })
    }
}

/// Logs disagreements (signature pass + simulation revert, or vice versa)
/// and infra errors as warnings. Agreement is silent.
fn log_simulation_outcome(
    signature: &Result<u64, SignatureValidationError>,
    simulation: &Result<SimulationSuccess, OrderSimulationError>,
    preview_order: &Order,
    full_app_data: &str,
) {
    let order_uid = preview_order.metadata.uid;
    let owner = preview_order.metadata.owner;
    let order_data = &preview_order.data;
    let order_signature = &preview_order.signature;
    match (signature, simulation) {
        (
            Ok(_),
            Err(OrderSimulationError::Reverted {
                reason,
                cause,
                tenderly_url,
                tenderly_request,
                summary,
            }),
        ) => {
            let tenderly_request_json = tenderly_request
                .as_deref()
                .and_then(|r| serde_json::to_string(r).ok())
                .unwrap_or_default();
            tracing::warn!(
                ?order_uid,
                ?owner,
                ?order_data,
                full_app_data,
                ?order_signature,
                ?reason,
                ?cause,
                ?summary,
                ?tenderly_url,
                tenderly_request = %tenderly_request_json,
                "order simulation disagreement: signature passed, simulation reverted",
            );
        }
        (Err(SignatureValidationError::Invalid), Ok(_)) => tracing::warn!(
            ?order_uid,
            ?owner,
            ?order_data,
            full_app_data,
            ?order_signature,
            "order simulation disagreement: signature invalid, simulation passed",
        ),
        (_, Err(OrderSimulationError::Infra(err))) => tracing::warn!(
            ?order_uid,
            ?owner,
            ?order_data,
            full_app_data,
            ?order_signature,
            ?err,
            "order simulation infra error",
        ),
        _ => {}
    }
}

/// Lets the settlement simulation alone decide about an order. The legacy
/// checks only decide if the simulation can't run, or if it only rejected an
/// EIP-1271 signature the operator chose not to validate at creation.
fn decide_by_simulation(
    simulation: Result<SimulationSuccess, OrderSimulationError>,
    checks_res: Result<u64, ValidationError>,
    order_uid: &OrderUid,
    order_hash: B256,
    eip1271_skip_creation_validation: bool,
) -> Result<u64, ValidationError> {
    match simulation {
        Ok(success) => {
            if let Err(err) = checks_res {
                tracing::info!(%order_uid, ?err, "order failing legacy checks accepted by simulation");
            }
            Ok(success.eip1271_signature_verification_gas)
        }
        Err(OrderSimulationError::Reverted { cause, .. })
            if eip1271_skip_creation_validation
                && *cause == RevertCause::InvalidEip1271Signature =>
        {
            checks_res
        }
        Err(OrderSimulationError::Reverted {
            reason,
            cause,
            tenderly_url,
            ..
        }) => {
            tracing::info!(%order_uid, ?reason, ?cause, ?tenderly_url, "order rejected by simulation");
            Err(simulation_rejection(*cause, reason, order_hash))
        }
        Err(OrderSimulationError::Infra(_)) => checks_res,
    }
}

/// The API error for an order whose simulated settlement reverted.
fn simulation_rejection(cause: RevertCause, reason: String, order_hash: B256) -> ValidationError {
    match cause {
        cause @ (RevertCause::WrapperSetupFailed { .. }
        | RevertCause::WrapperExitFailed { .. }
        | RevertCause::CallerNotSolver { .. }
        | RevertCause::PreHookFailed { .. }
        | RevertCause::HookGasLimitTooHigh
        | RevertCause::PayoutFailed { .. }
        | RevertCause::PostHookFailed { .. }
        | RevertCause::Other) => ValidationError::OrderSimulationFailed { cause, reason },
        // all other errors already had an API error they can be mapped to
        // cleanly (for backwards compatibility)
        RevertCause::InvalidEip1271Signature => {
            ValidationError::InvalidEip1271Signature(order_hash)
        }
        RevertCause::InsufficientBalance => ValidationError::InsufficientBalance,
        RevertCause::InsufficientAllowance => ValidationError::InsufficientAllowance,
        // The transfer check reports the token's raw revert data.
        RevertCause::SellTokenTransferFailed { error } => {
            ValidationError::TransferSimulationFailed(Revert::from(error).abi_encode())
        }
    }
}

#[cfg_attr(any(test, feature = "test-util"), mockall::automock)]
#[async_trait::async_trait]
pub trait OrderValidating: Send + Sync {
    /// Partial (aka Pre-) Validation is aimed at catching malformed order data
    /// during the fee & quote phase (i.e. before the order is signed).
    /// Thus, partial validation *doesn't* verify:
    ///     - signatures
    ///     - user sell balances or fee sufficiency.
    ///
    /// Specifically, but *does* verify:
    ///     - if buy token is native asset, receiver is not a smart contract,
    ///     - the sell token is not the native asset,
    ///     - the sender is not a banned user,
    ///     - the order validity is appropriate,
    ///     - buy_token is not the same as sell_token,
    ///     - buy and sell token destination and source are supported.
    ///     - buy & sell tokens passed "bad token" detection,
    async fn partial_validate(&self, order: PreOrderData) -> Result<(), PartialValidationError>;

    /// This validates an order's app-data and returns the parsed
    /// `ProtocolAppData` value along with the corresponding rendered
    /// interactions that were specified in the `app_data`.
    async fn validate_app_data(
        &self,
        app_data: &OrderCreationAppData,
        full_app_data_override: &Option<String>,
    ) -> Result<OrderAppData, AppDataValidationError>;

    /// This is the full order validation performed at the time of order
    /// placement (i.e. once all the required fields on an Order are
    /// provided). Specifically, verifying that
    ///     - buy & sell amounts are non-zero,
    ///     - order's signature recovers correctly
    ///     - fee is sufficient,
    ///     - user has sufficient (transferable) funds to execute the order.
    ///
    /// Furthermore, full order validation also calls partial_validate to ensure
    /// that other aspects of the order are not malformed.
    ///
    /// `full_app_data_override` can be used when the order specifies only a
    /// contract app data hash without the full app data. In this case
    /// `full_app_data_override` is used as the full app data and the contract
    /// app data hash is not validated against it (the hash doesn't have to
    /// match). The full app data is still otherwise validated.
    async fn validate_and_construct_order(
        &self,
        order: OrderCreation,
        domain_separator: &DomainSeparator,
        settlement_contract: Address,
        full_app_data_override: Option<String>,
    ) -> Result<(Order, Option<Quote>), ValidationError>;
}

#[derive(Debug)]
pub enum PartialValidationError {
    Forbidden,
    ValidTo(OrderValidToError),
    InvalidNativeSellToken,
    SameBuyAndSellToken,
    UnsupportedBuyTokenDestination(BuyTokenDestination),
    UnsupportedSellTokenSource(SellTokenSource),
    UnsupportedToken { token: Address, reason: String },
    Other(anyhow::Error),
}

impl From<OrderValidToError> for PartialValidationError {
    fn from(err: OrderValidToError) -> Self {
        Self::ValidTo(err)
    }
}

#[derive(Debug)]
pub enum AppDataValidationError {
    Mismatch {
        provided: AppDataHash,
        actual: AppDataHash,
    },
    Invalid(anyhow::Error),
    /// The app data asks to wait for a canonical batch, but canonical batches
    /// aren't configured.
    WaitForCowDisabled,
}

#[derive(Debug)]
pub enum ValidationError {
    Partial(PartialValidationError),
    AppData(AppDataValidationError),
    /// Unable to compute quote because of a price estimation error.
    PriceForQuote(PriceEstimationError),
    /// Orders with positive signed fee amount are deprecated
    NonZeroFee,
    InsufficientBalance,
    InsufficientAllowance,
    InvalidSignature,
    /// If fee and sell amount overflow u256
    SellAmountOverflow,
    TransferSimulationFailed(Vec<u8>),
    /// The order's simulated settlement reverted for a cause the legacy checks
    /// have no error for. `reason` is the settlement's revert reason.
    OrderSimulationFailed {
        cause: RevertCause,
        reason: String,
    },
    /// The specified on-chain signature requires the from address of the
    /// order signer.
    MissingFrom,
    /// The signer in the appdata metadata does not match the provided from
    /// value.
    AppdataFromMismatch(AppdataFromMismatch),
    WrongOwner(signature::Recovered),
    /// An invalid EIP-1271 signature, where the on-chain validation check
    /// reverted or did not return the expected value.
    InvalidEip1271Signature(B256),
    ZeroAmount,
    /// `valid_from` leaves too small a window before `valid_to` for the order
    /// to be settled.
    InvalidValidFrom,
    /// The order waits for the next canonical batch but expires less than the
    /// minimum validity period after that batch starts.
    InsufficientValidToForCanonicalBatch,
    /// The order waits for a canonical batch but is signed with a
    /// presignature, which isn't supported.
    WaitForCowPreSignUnsupported,
    /// The order opts into the fast path but the signed limit price doesn't
    /// leave room for the configured protocol and partner volume fees.
    /// Applying those fees would push the effective execution price past
    /// the user's limit, making the order unfillable on chain.
    FastPathLimitTooTight,
    IncompatibleSigningScheme,
    TooManyLimitOrders,
    TooMuchGas,
    QuoteNotVerified,
    /// The app-data names a wrapper that can't be trusted to settle the order.
    InvalidWrapper(Address),
    Other(anyhow::Error),
}

impl From<AppDataValidationError> for ValidationError {
    fn from(value: AppDataValidationError) -> Self {
        Self::AppData(value)
    }
}

impl From<VerificationError> for ValidationError {
    fn from(err: VerificationError) -> Self {
        match err {
            VerificationError::UnableToRecoverSigner(_) => Self::InvalidSignature,
            VerificationError::UnexpectedSigner(recovered) => Self::WrongOwner(recovered),
            VerificationError::MissingFrom => Self::MissingFrom,
            VerificationError::AppdataFromMismatch(mismatch) => Self::AppdataFromMismatch(mismatch),
        }
    }
}

impl From<CalculateQuoteError> for ValidationError {
    fn from(err: CalculateQuoteError) -> Self {
        match err {
            CalculateQuoteError::Price {
                source: PriceEstimationError::UnsupportedToken { token, reason },
                ..
            } => {
                ValidationError::Partial(PartialValidationError::UnsupportedToken { token, reason })
            }
            CalculateQuoteError::Price {
                source: PriceEstimationError::ProtocolInternal(err),
                ..
            }
            | CalculateQuoteError::Other(err) => ValidationError::Other(err),
            CalculateQuoteError::Price { source, .. } => ValidationError::PriceForQuote(source),
            CalculateQuoteError::QuoteNotVerified => ValidationError::QuoteNotVerified,
            // This should never happen because we only calculate quotes with
            // `SellAmount::AfterFee`, meaning that the sell amount does not
            // need to be higher than the computed fee amount. Don't bubble up
            // and handle these errors in a general way.
            err @ CalculateQuoteError::SellAmountDoesNotCoverFee { .. } => {
                ValidationError::Other(anyhow!(err).context("unexpected quote calculation error"))
            }
        }
    }
}

#[cfg_attr(any(test, feature = "test-util"), mockall::automock)]
#[async_trait]
pub trait LimitOrderCounting: Send + Sync {
    async fn count(&self, owner: Address) -> Result<u64>;
}

pub use configs::orderbook::order_validation::SameTokensPolicy;

/// Whether an order's sell and buy tokens are effectively the same asset. A
/// native-token buy (`BUY_ETH_ADDRESS`) counts as the wrapped `native_token`,
/// so e.g. selling WETH to buy native ETH is a same-token trade.
pub fn is_same_buy_and_sell_token(
    sell_token: Address,
    buy_token: Address,
    native_token: Address,
) -> bool {
    let same_token = sell_token == buy_token;
    let wrapped_for_native = sell_token == native_token && buy_token == BUY_ETH_ADDRESS;
    same_token || wrapped_for_native
}

fn validate_same_sell_and_buy_token(
    policy: &SameTokensPolicy,
    order: &PreOrderData,
    native_token: &Address,
) -> Result<(), PartialValidationError> {
    let same_token = is_same_buy_and_sell_token(order.sell_token, order.buy_token, *native_token);

    if !same_token {
        return Ok(());
    }

    match (policy, order.kind) {
        (SameTokensPolicy::Allow, _) => Ok(()),
        (SameTokensPolicy::AllowSell, OrderKind::Sell) => Ok(()),
        _ => Err(PartialValidationError::SameBuyAndSellToken),
    }
}

#[derive(Clone)]
pub struct OrderValidator {
    /// For Pre/Partial-Validation: performed during fee & quote phase
    /// when only part of the order data is available
    native_token: WETH9::Instance,
    banned_users: Arc<order_validation::banned::Users>,
    validity_configuration: OrderValidPeriodConfiguration,
    /// Whether to skip EIP-1271 signature validation.
    eip1271_skip_creation_validation: bool,
    deny_listed_tokens: DenyListedTokens,
    hooks: HooksTrampoline::Instance,
    /// For Full-Validation: performed time of order placement
    quoter: Arc<dyn OrderQuoting>,
    balance_fetcher: Arc<dyn BalanceFetching>,
    signature_validator: Arc<dyn SignatureValidating>,
    order_simulator: OrderSimulator,
    limit_order_counter: Arc<dyn LimitOrderCounting>,
    max_limit_orders_per_user: u64,
    app_data_validator: Validator,
    max_gas_per_order: u64,
    same_tokens_policy: SameTokensPolicy,
    /// The volume fees the fast-path limit-price check leaves room for.
    volume_fees: Arc<FeeEngineVolumeFees>,
    wrapper_validator: order_validation::wrappers::Validator,
    /// `None` when canonical batches are off.
    canonical_batch_interval: Option<CanonicalBatchInterval>,
}

#[derive(Debug, Eq, PartialEq, Default)]
pub struct PreOrderData {
    pub owner: Address,
    pub sell_token: Address,
    pub buy_token: Address,
    pub receiver: Receiver,
    pub valid_to: u32,
    pub partially_fillable: bool,
    pub buy_token_balance: BuyTokenDestination,
    pub sell_token_balance: SellTokenSource,
    pub signing_scheme: SigningScheme,
    pub kind: OrderKind,
}

impl PreOrderData {
    pub fn from_order_creation(
        owner: Address,
        order: &OrderData,
        signing_scheme: SigningScheme,
    ) -> Self {
        Self {
            owner,
            sell_token: order.sell_token,
            buy_token: order.buy_token,
            receiver: order.receiver,
            valid_to: order.valid_to,
            partially_fillable: order.partially_fillable,
            buy_token_balance: order.buy_token_balance,
            sell_token_balance: order.sell_token_balance,
            signing_scheme,
            kind: order.kind,
        }
    }
}

/// Length of the `nestedAppData` prefix of an auth wrapper's data: the hash of
/// the order's app-data document without that wrapper's entry.
const NESTED_APP_DATA_LEN: usize = 32;

/// Offset of the wrapper-specific params in an auth wrapper's data, which is
/// laid out as `nestedAppData(32) ‖ order(384) ‖ signature(65) ‖ params`. The
/// order is EIP-712 encoded and the signature authorizes it for the wrapper.
const AUTH_WRAPPER_PARAMS_OFFSET: usize = NESTED_APP_DATA_LEN + 384 + 65;

pub struct OrderAppData {
    pub inner: ValidatedAppData,
    pub interactions: Interactions,
}

impl OrderValidator {
    /// Returns whether one of the order's wrappers is an auth wrapper that
    /// commits to `expected` as the order's on-chain appData, so the order
    /// can be stored under `expected` although it isn't
    /// `keccak256(full_app_data)`.
    ///
    /// A wrapper qualifies only if all of these hold, checked in this order
    /// so the cheap local checks run before any RPC call:
    /// 1. It isn't omittable. Solvers may drop an omittable wrapper, and the
    ///    point of this feature is that the wrapper does additional checks.
    /// 2. Its data is long enough to hold the auth wrapper layout (see
    ///    [`AUTH_WRAPPER_PARAMS_OFFSET`]).
    /// 3. The data's `nestedAppData` prefix is the hash of `full_app_data`
    ///    without this wrapper's entry (see [`app_data::without_wrapper`]). The
    ///    wrapper checks the order against this prefix on-chain, so it must
    ///    match the document solvers get.
    /// 4. The wrapper can be trusted to settle orders (see
    ///    [`order_validation::wrappers::Validator`]), since any contract could
    ///    claim to compute the envelope.
    /// 5. The wrapper's `computeOrderAppData(document, params)` returns
    ///    `expected`, where `document` is `full_app_data` without this
    ///    wrapper's entry and `params` is the data from
    ///    [`AUTH_WRAPPER_PARAMS_OFFSET`] on.
    ///
    /// Any RPC or decode error counts as "doesn't qualify", so the order
    /// falls through to the standard `AppDataHashMismatch` rejection.
    ///
    /// The envelope doesn't depend on the order, so orders with the same
    /// document (without the wrapper) and params share it. Their full
    /// documents differ though, since the wrapper data embeds the order and
    /// its authorization, and only one document can be stored per appData.
    /// Clients tell such orders apart by adding a salt to the document.
    async fn auth_wrapper_envelope_matches(
        &self,
        full_app_data: &str,
        wrappers: &[app_data::WrapperCall],
        expected: AppDataHash,
    ) -> bool {
        let expected = B256::from(expected.0);
        for (index, wrapper) in wrappers.iter().enumerate() {
            if wrapper.is_omittable || wrapper.data.len() < AUTH_WRAPPER_PARAMS_OFFSET {
                continue;
            }
            let Some(document) = app_data::without_wrapper(full_app_data.as_bytes(), index) else {
                continue;
            };
            if wrapper.data[..NESTED_APP_DATA_LEN]
                != app_data::hash_full_app_data(document.as_bytes())
            {
                continue;
            }
            let call = BasicAuthWrapper::BasicAuthWrapper::computeOrderAppDataCall {
                nestedAppData: document,
                wrapperParams: wrapper.data[AUTH_WRAPPER_PARAMS_OFFSET..].to_vec().into(),
            };
            let envelope = self
                .wrapper_validator
                .auth_wrapper_order_app_data(wrapper.address, call)
                .await;
            if matches!(envelope, Ok(Some(envelope)) if envelope == expected) {
                return true;
            }
        }
        false
    }

    #[expect(clippy::too_many_arguments)]
    pub fn new(
        native_token: WETH9::Instance,
        banned_users: Arc<order_validation::banned::Users>,
        validity_configuration: OrderValidPeriodConfiguration,
        eip1271_skip_creation_validation: bool,
        deny_listed_tokens: DenyListedTokens,
        hooks: HooksTrampoline::Instance,
        quoter: Arc<dyn OrderQuoting>,
        balance_fetcher: Arc<dyn BalanceFetching>,
        signature_validator: Arc<dyn SignatureValidating>,
        order_simulator: OrderSimulator,
        limit_order_counter: Arc<dyn LimitOrderCounting>,
        max_limit_orders_per_user: u64,
        app_data_validator: Validator,
        max_gas_per_order: u64,
        same_tokens_policy: SameTokensPolicy,
        volume_fees: Arc<FeeEngineVolumeFees>,
        wrapper_validator: order_validation::wrappers::Validator,
    ) -> Self {
        Self {
            native_token,
            banned_users,
            validity_configuration,
            eip1271_skip_creation_validation,
            deny_listed_tokens,
            hooks,
            quoter,
            balance_fetcher,
            signature_validator,
            order_simulator,
            limit_order_counter,
            max_limit_orders_per_user,
            app_data_validator,
            max_gas_per_order,
            same_tokens_policy,
            volume_fees,
            wrapper_validator,
            canonical_batch_interval: None,
        }
    }

    pub fn with_canonical_batch_interval(
        mut self,
        interval: Option<CanonicalBatchInterval>,
    ) -> Self {
        self.canonical_batch_interval = interval;
        self
    }

    /// Validates that a fast-path order's signed sell/buy amounts leave
    /// enough room for the compounded protocol + partner volume fees the
    /// autopilot would charge at settlement time.
    fn check_fast_path_limit_price_fits(
        &self,
        order: &Order,
        quote: &Quote,
        app_data: &ValidatedAppData,
    ) -> Result<(), ValidationError> {
        let data = &order.data;
        crate::fee::check_fast_path_limit_fits(
            data.kind,
            data.sell_amount,
            data.buy_amount,
            quote.sell_amount,
            quote.buy_amount,
            self.volume_fees
                .fast_path_volume_fees(order, quote, app_data),
        )
        .map_err(|_| ValidationError::FastPathLimitTooTight)
    }

    async fn check_max_limit_orders(&self, owner: Address) -> Result<(), ValidationError> {
        let num_limit_orders = self
            .limit_order_counter
            .count(owner)
            .await
            .map_err(ValidationError::Other)?;
        if num_limit_orders >= self.max_limit_orders_per_user {
            return Err(ValidationError::TooManyLimitOrders);
        }
        Ok(())
    }

    /// Converts the provided pre and post [`Hooks`] into pre and post
    /// [`Interactions`], respectively.
    ///
    /// This is done by returning the [`HooksTrampoline`] `execute` calldata
    /// with the (pre/post) hooks calldata as the parameter.
    pub fn custom_interactions(&self, hooks: &Hooks) -> Interactions {
        let to_interactions = |hooks: &[Hook]| -> Vec<InteractionData> {
            if hooks.is_empty() {
                vec![]
            } else {
                vec![InteractionData {
                    target: *self.hooks.address(),
                    value: alloy::primitives::U256::ZERO,
                    call_data: self
                        .hooks
                        .execute(
                            hooks
                                .iter()
                                .map(|hook| HooksTrampoline::HooksTrampoline::Hook {
                                    target: hook.target,
                                    callData: alloy::primitives::Bytes::from(
                                        hook.call_data.clone(),
                                    ),
                                    gasLimit: alloy::primitives::U256::from(hook.gas_limit),
                                })
                                .collect(),
                        )
                        .calldata()
                        .to_vec(),
                }]
            }
        };

        Interactions {
            pre: to_interactions(&hooks.pre),
            post: to_interactions(&hooks.post),
        }
    }

    async fn simulate_token_transfer(
        &self,
        order: &OrderCreation,
        owner: Address,
        app_data: &OrderAppData,
        transfer_amount: U256,
    ) -> Result<(), TransferSimulationError> {
        self.balance_fetcher
            .can_transfer(
                &account_balances::Query {
                    token: order.data().sell_token,
                    owner,
                    source: order.data().sell_token_balance,
                    interactions: app_data.interactions.pre.clone(),
                    balance_override: app_data.inner.protocol.flashloan.as_ref().map(|loan| {
                        BalanceOverrideRequest {
                            token: loan.token,
                            holder: loan.receiver,
                            amount: loan.amount,
                        }
                    }),
                },
                transfer_amount,
            )
            .await
    }

    /// Verifies that tokens can actually be transferred from the user account
    /// to the settlement contract (takes pre-hooks into account).
    async fn ensure_token_is_transferable(
        &self,
        order: &OrderCreation,
        owner: Address,
        app_data: &OrderAppData,
    ) -> Result<(), ValidationError> {
        let simulate_transfers = async |transfer_amounts: &[U256]| {
            let mut res = Ok(());
            let has_wrappers = !app_data.inner.protocol.wrappers.is_empty();

            for transfer_amount in transfer_amounts {
                let Err(err) = self
                    .simulate_token_transfer(order, owner, app_data, *transfer_amount)
                    .await
                else {
                    return Ok(());
                };

                res = match err {
                    TransferSimulationError::InsufficientAllowance
                    | TransferSimulationError::InsufficientBalance
                    | TransferSimulationError::TransferFailed(_)
                        if order.signature == Signature::PreSign || has_wrappers =>
                    {
                        // Pre-sign orders do not require sufficient balance or
                        // allowance. The idea is that
                        // this allows smart contracts to place orders bundled
                        // with other transactions that
                        // either produce the required balance or set the
                        // allowance. This would, for example, allow a Gnosis
                        // Safe to bundle the
                        // pre-signature transaction with a WETH wrap and WETH
                        // approval to the vault relayer
                        // contract.
                        //
                        // Similarly, orders with wrappers may produce the
                        // required balance or allowance
                        // as part of the wrapper execution.
                        return Ok(());
                    }
                    TransferSimulationError::InsufficientAllowance => {
                        // This error will be triggered regardless of the amount
                        return Err(ValidationError::InsufficientAllowance);
                    }
                    TransferSimulationError::InsufficientBalance => {
                        // Since the amount either starts at 1 atom, or is set
                        // to the full sell token amount
                        // if this error is triggered then it
                        // will be triggered for the other amounts too
                        return Err(ValidationError::InsufficientBalance);
                    }
                    TransferSimulationError::TransferFailed(reason) => {
                        Err(ValidationError::TransferSimulationFailed(reason))
                    }
                    TransferSimulationError::Other(err) => {
                        tracing::warn!("TransferSimulation failed: {:?}", err);
                        Err(ValidationError::TransferSimulationFailed(Vec::new()))
                    }
                };
            }
            res
        };

        if order.full_balance_check {
            // If requested at order creation, simulate transferring full
            // sell_amount into the settlement contract.
            // This will ensure the account has enough allowance and balance for
            // the transfer at the order creation time.
            simulate_transfers([order.data().sell_amount].as_slice()).await
        } else {
            // Simulate transferring a small token balance into the settlement
            // contract. As a spam protection we require that an
            // account must have at least 1 atom of the sell_token.
            // However, some tokens (e.g. rebasing tokens) actually run
            // into numerical issues with such small amounts. But there are also
            // tokens where a single atom is already quite expensive
            // (tokenized stocks). To cover both cases we simulate
            // multiple small transfers. As soon as one
            // passes we consider the token transferable. If all transfers fail
            // we return the last error.
            match simulate_transfers([1, 10, 100].map(U256::from).as_slice()).await {
                // A zero/low balance is acceptable as long as the owner has
                // already set a real on-chain approval that covers the order
                // (spam protection).
                Err(ValidationError::InsufficientBalance) => {
                    let data = order.data();
                    let approval = self
                        .balance_fetcher
                        .allowance(owner, data.sell_token, data.sell_token_balance)
                        .await
                        .map_err(ValidationError::Other)?;
                    if approval >= data.sell_amount {
                        Ok(())
                    } else {
                        Err(ValidationError::InsufficientBalance)
                    }
                }
                other => other,
            }
        }
    }

    /// Validates the order against the execution mode in its app data and
    /// returns the `valid_from` to store for it.
    fn validate_execution_mode(
        &self,
        app_data: &OrderAppData,
        order: &OrderData,
        signing_scheme: SigningScheme,
    ) -> Result<Option<u32>, ValidationError> {
        match app_data.inner.protocol.execution_mode {
            ExecutionMode::RegularAuction => Ok(None),
            // The autopilot's fast-path handler owns `valid_from` for
            // these orders (see `crates/autopilot/src/fast_path.rs`); the
            // orderbook writes `NULL` so the handler can classify the
            // order after placement.
            ExecutionMode::FastPath => Ok(None),
            // The autopilot sets `valid_from` to the canonical batch the
            // order joins when it first sees the order.
            ExecutionMode::WaitForCow => {
                // It does so whether or not the presignature has landed, and
                // a presignature can take minutes (e.g. a Safe transaction),
                // so the order would likely miss its batch.
                if signing_scheme == SigningScheme::PreSign {
                    return Err(ValidationError::WaitForCowPreSignUnsupported);
                }
                self.check_valid_through_next_canonical_batch(order, time::now_in_epoch_seconds())?;
                Ok(None)
            }
            ExecutionMode::ValidFrom(valid_from) => {
                let min = self.validity_configuration.min.as_secs();
                if u64::from(order.valid_to) < u64::from(valid_from) + min {
                    return Err(ValidationError::InvalidValidFrom);
                }
                Ok(Some(valid_from))
            }
        }
    }

    /// Rejects a wait-for-CoW order placed at `now` when canonical batches
    /// are off, or when the order expires less than the minimum validity
    /// period after the next batch starts. The autopilot leaves out orders
    /// that are about to expire, so such an order couldn't trade in its
    /// batch.
    fn check_valid_through_next_canonical_batch(
        &self,
        order: &OrderData,
        now: u32,
    ) -> Result<(), ValidationError> {
        let interval = self
            .canonical_batch_interval
            .ok_or(ValidationError::AppData(
                AppDataValidationError::WaitForCowDisabled,
            ))?;
        let next_batch = interval.next_batch(now);
        let min = self.validity_configuration.min.as_secs();
        if u64::from(order.valid_to) < u64::from(next_batch) + min {
            return Err(ValidationError::InsufficientValidToForCanonicalBatch);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl OrderValidating for OrderValidator {
    #[instrument(skip_all)]
    async fn partial_validate(&self, order: PreOrderData) -> Result<(), PartialValidationError> {
        // only check the receiver if it's actually different from the owner
        let receiver = order.receiver.resolve(order.owner);
        let receiver_check = receiver.ne(&order.owner).then_some(receiver);

        if !self
            .banned_users
            .banned(std::iter::once(order.owner).chain(receiver_check))
            .await
            .is_empty()
        {
            return Err(PartialValidationError::Forbidden);
        }

        if order.buy_token_balance != BuyTokenDestination::Erc20 {
            return Err(PartialValidationError::UnsupportedBuyTokenDestination(
                order.buy_token_balance,
            ));
        }

        if order.sell_token_balance != SellTokenSource::Erc20 {
            return Err(PartialValidationError::UnsupportedSellTokenSource(
                order.sell_token_balance,
            ));
        }

        self.validity_configuration.validate_period(&order)?;
        validate_same_sell_and_buy_token(
            &self.same_tokens_policy,
            &order,
            self.native_token.address(),
        )?;

        if order.sell_token == BUY_ETH_ADDRESS {
            return Err(PartialValidationError::InvalidNativeSellToken);
        }

        for token in &[order.sell_token, order.buy_token] {
            if self.deny_listed_tokens.contains(token) {
                return Err(PartialValidationError::UnsupportedToken {
                    token: *token,
                    reason: "token is deny listed".to_string(),
                });
            }
        }

        Ok(())
    }

    /// Validates the provided app data, returning an [`OrderAppData`] if valid.
    ///
    /// The validation entails verifying that the app data is well formed and
    /// its size.
    ///
    /// * In the case the app data contains both a hash and the data, the data
    ///   must hash to it, unless an auth wrapper vouches for the hash (see
    ///   [`Self::auth_wrapper_envelope_matches`]).
    /// * The app data the override will be ignored unless the provided app data
    ///   is a hash.
    async fn validate_app_data(
        &self,
        app_data: &OrderCreationAppData,
        full_app_data_override: &Option<String>,
    ) -> Result<OrderAppData, AppDataValidationError> {
        let validate = |app_data: &str| -> Result<_, AppDataValidationError> {
            let app_data = self
                .app_data_validator
                .validate(app_data.as_bytes())
                .map_err(AppDataValidationError::Invalid)?;
            Ok(app_data)
        };

        let app_data = match app_data {
            OrderCreationAppData::Both { full, expected } => {
                let validated = validate(full)?;
                if validated.hash == *expected {
                    validated
                } else if self
                    .auth_wrapper_envelope_matches(
                        &validated.document,
                        &validated.protocol.wrappers,
                        *expected,
                    )
                    .await
                {
                    ValidatedAppData {
                        hash: *expected,
                        ..validated
                    }
                } else {
                    return Err(AppDataValidationError::Mismatch {
                        provided: *expected,
                        actual: validated.hash,
                    });
                }
            }
            OrderCreationAppData::Hash { hash } => {
                // Eventually we're not going to accept orders that set only a
                // hash and where we can't find full app data elsewhere.
                let validated = if let Some(full) = full_app_data_override {
                    validate(full)?
                } else {
                    return Err(AppDataValidationError::Invalid(anyhow!(
                        "Unknown pre-image for app data hash {:?}",
                        hash,
                    )));
                };

                // Keep the validated document, since the order creation
                // simulator re-parses this document to rebuild
                // the pre/post hooks, so dropping it
                // makes the simulation skip the hooks (e.g. a permit approval)
                // and revert spuriously.
                ValidatedAppData {
                    hash: *hash,
                    document: validated.document,
                    protocol: validated.protocol,
                }
            }
            OrderCreationAppData::Full { full } => validate(full)?,
        };
        if matches!(app_data.protocol.execution_mode, ExecutionMode::WaitForCow)
            && self.canonical_batch_interval.is_none()
        {
            return Err(AppDataValidationError::WaitForCowDisabled);
        }

        let interactions = self.custom_interactions(&app_data.protocol.hooks);

        Ok(OrderAppData {
            inner: app_data,
            interactions,
        })
    }

    #[instrument(skip_all)]
    async fn validate_and_construct_order(
        &self,
        order: OrderCreation,
        domain_separator: &DomainSeparator,
        settlement_contract: Address,
        full_app_data_override: Option<String>,
    ) -> Result<(Order, Option<Quote>), ValidationError> {
        // Happens before signature verification because a miscalculated app
        // data hash by the API user would lead to being unable to
        // validate the signature below.
        let app_data = self
            .validate_app_data(&order.app_data, &full_app_data_override)
            .await?;
        let app_data_signer = app_data.inner.protocol.signer;

        let owner = order.verify_owner(domain_separator, app_data_signer)?;
        tracing::debug!(?owner, "recovered owner from order and signature");
        let signing_scheme = order.signature.scheme();
        let data = OrderData {
            app_data: app_data.inner.hash,
            ..order.data()
        };
        let uid = data.uid(domain_separator, owner);

        // Cheap in-memory rejection checks run before the eth_call-driven
        // verification step below so banned users, forbidden tokens, and
        // zero-amount orders fail fast without consuming a simulation-node
        // round-trip.
        if data.buy_amount.is_zero() || data.sell_amount.is_zero() {
            return Err(ValidationError::ZeroAmount);
        }
        // Historically an order paid for its execution by signing a fixed
        // `fee_amount` upfront which the API quoted and enforced at placement
        // time. Fees have since moved into the limit price & slippage
        // tolerance. A non-zero signed fee is rejected instead
        // of being silently kept as an extra payment to the protocol.
        if !data.fee_amount.is_zero() {
            return Err(ValidationError::NonZeroFee);
        }
        let valid_from = self.validate_execution_mode(&app_data, &data, signing_scheme)?;

        let pre_order = PreOrderData::from_order_creation(owner, &data, signing_scheme);
        self.partial_validate(pre_order)
            .await
            .map_err(ValidationError::Partial)?;

        let wrappers: Vec<_> = app_data
            .inner
            .protocol
            .wrappers
            .iter()
            .map(|w| w.address)
            .collect();
        if let Some(wrapper) = self
            .wrapper_validator
            .find_invalid(&wrappers)
            .await
            .map_err(|err| ValidationError::Other(err.into()))?
        {
            return Err(ValidationError::InvalidWrapper(wrapper));
        }

        let preview_order = Order {
            metadata: OrderMetadata {
                owner,
                uid,
                ..Default::default()
            },
            data,
            signature: order.signature.clone(),
            interactions: app_data.interactions.clone(),
        };
        let full_app_data = app_data.inner.document.clone();
        let hash = hashed_eip712_message(domain_separator, &data.hash_struct());

        let eip1271_check = if let Signature::Eip1271(sig) = &order.signature
            && !self.eip1271_skip_creation_validation
        {
            Some(SignatureCheck::new(
                owner,
                hash.0,
                sig.to_owned(),
                app_data.interactions.pre.clone(),
                app_data
                    .inner
                    .protocol
                    .flashloan
                    .as_ref()
                    .map(|loan| BalanceOverrideRequest {
                        token: loan.token,
                        holder: loan.receiver,
                        amount: loan.amount,
                    }),
            ))
        } else {
            None
        };

        let simulation_decides = self
            .order_simulator
            .ignores_legacy_checks_for(&app_data.inner);

        // All checks run whichever one decides: disagreements get logged, and
        // the legacy checks back up the simulation (see
        // `decide_by_simulation`).
        let signature_fut = OptionFuture::from(eip1271_check.map(|check| {
            self.signature_validator
                .validate_signature_and_get_additional_gas(check)
        }));
        let simulation_fut = self.order_simulator.simulate_with_timeout(
            &preview_order,
            &full_app_data,
            order.full_balance_check,
        );
        let transfer_fut = self.ensure_token_is_transferable(&order, owner, &app_data);
        let (signature_opt, simulation, transfer_res) =
            tokio::join!(signature_fut, simulation_fut, transfer_fut);

        let signature_res = signature_opt.unwrap_or(Ok(0));
        log_simulation_outcome(&signature_res, &simulation, &preview_order, &full_app_data);
        let signature_res = signature_res.map_err(|err| match err {
            SignatureValidationError::Invalid => ValidationError::InvalidEip1271Signature(hash),
            SignatureValidationError::Other(err) => ValidationError::Other(err),
        });
        let checks_res = match (signature_res, transfer_res) {
            (Ok(gas_limit), Ok(())) => Ok(gas_limit),
            (Err(err), _) | (Ok(_), Err(err)) => Err(err),
        };
        let verification_gas_limit = if simulation_decides {
            decide_by_simulation(
                simulation,
                checks_res,
                &preview_order.metadata.uid,
                hash,
                self.eip1271_skip_creation_validation,
            )?
        } else {
            checks_res?
        };

        let verification = Verification {
            from: owner,
            receiver: order.receiver,
            app_data: Arc::new(app_data.inner.document.clone()),
        };

        let quote_parameters = QuoteSearchParameters {
            sell_token: data.sell_token,
            buy_token: data.buy_token,
            sell_amount: data.sell_amount,
            buy_amount: data.buy_amount,
            fee_amount: data.fee_amount,
            kind: data.kind,
            signing_scheme: convert_signing_scheme_into_quote_signing_scheme(
                order.signature.scheme(),
                true,
                verification_gas_limit,
            )
            .map_err(|_| ValidationError::InvalidSignature)?,
            hook_gas: app_data.inner.protocol.hooks.gas_limit(),
            verification,
            fast_path: matches!(
                app_data.inner.protocol.execution_mode,
                ExecutionMode::FastPath
            ),
        };

        let quote = match get_or_create_quote(&*self.quoter, &quote_parameters, order.quote_id)
            .await
        {
            Ok(quote) => {
                // Out of market orders are the ones a user can accumulate, so
                // cap how many of them a single owner may have open.
                if is_order_outside_market_price(
                    &Amounts {
                        sell: data.sell_amount,
                        buy: data.buy_amount,
                        fee: data.fee_amount,
                    },
                    &Amounts {
                        sell: quote.sell_amount,
                        buy: quote.buy_amount,
                        fee: quote.fee_amount,
                    },
                    data.kind,
                ) {
                    tracing::debug!(%uid, ?owner, "order being flagged as outside market price");
                    self.check_max_limit_orders(owner).await?;
                }
                Some(quote)
            }
            // If there is not enough liquidity, it's still possible to place
            // this order (as an implicit out of market order)
            Err(ValidationError::PriceForQuote(PriceEstimationError::NoLiquidity)) => {
                tracing::debug!("placing order without quote");
                None
            }
            Err(other) => return Err(other),
        };

        if quote.as_ref().is_some_and(|quote| {
            // Quoted gas does not include gas for ERC1271 signatures.
            quote.data.fee_parameters.gas_amount as u64
                + quote_parameters.additional_cost(quote.data.verified)
                > self.max_gas_per_order
        }) {
            return Err(ValidationError::TooMuchGas);
        }

        let fast_path = matches!(
            app_data.inner.protocol.execution_mode,
            ExecutionMode::FastPath
        );
        let wait_for_cow = matches!(
            app_data.inner.protocol.execution_mode,
            ExecutionMode::WaitForCow
        );

        let order = Order {
            metadata: OrderMetadata {
                owner,
                creation_date: chrono::offset::Utc::now(),
                uid,
                settlement_contract,
                full_app_data: match order.app_data {
                    OrderCreationAppData::Both { full, .. }
                    | OrderCreationAppData::Full { full } => Some(full),
                    OrderCreationAppData::Hash { .. } => full_app_data_override,
                },
                quote: quote
                    .as_ref()
                    .map(|q| q.try_to_model_order_quote())
                    .transpose()
                    .map_err(ValidationError::Other)?,
                valid_from,
                fast_path,
                wait_for_cow,
                ..Default::default()
            },
            signature: order.signature.clone(),
            data,
            interactions: app_data.interactions,
        };

        if fast_path {
            let Some(quote) = &quote else {
                return Err(ValidationError::FastPathLimitTooTight);
            };
            // Fast-path settlement has no surplus by design — the solver's
            // on-chain output is what the quote said. Any volume fees the
            // autopilot would charge at settlement time eat into that
            // output. If the user signed a limit that doesn't leave room
            // for those fees, the trade would revert on chain and the
            // solver would be blamed for a failure they had no way to
            // avoid. Reject at placement instead so integrators find out
            // before signing rather than after landing an un-settleable
            // order.
            self.check_fast_path_limit_price_fits(&order, quote, &app_data.inner)?;
        }

        Ok((order, quote))
    }
}

/// Order validity period configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OrderValidPeriodConfiguration {
    pub min: Duration,
    pub max: Duration,
}

impl OrderValidPeriodConfiguration {
    /// Creates an configuration where any `validTo` is accepted.
    pub fn any() -> Self {
        Self {
            min: Duration::ZERO,
            max: Duration::MAX,
        }
    }

    /// Validates an order's timestamp based on additional data.
    fn validate_period(&self, order: &PreOrderData) -> Result<(), OrderValidToError> {
        let now = time::now_in_epoch_seconds();
        if order.valid_to < time::timestamp_after_duration(now, self.min) {
            return Err(OrderValidToError::Insufficient);
        }
        if order.valid_to > time::timestamp_after_duration(now, self.max(order)) {
            return Err(OrderValidToError::Excessive);
        }

        Ok(())
    }

    /// Returns the maximum valid timestamp for the specified order.
    fn max(&self, order: &PreOrderData) -> Duration {
        // For now, there is no maximum `validTo` for pre-sign orders as a hack
        // for dealing with signature collection times. We should probably
        // revisit this.
        if order.signing_scheme == SigningScheme::PreSign {
            return Duration::MAX;
        }
        self.max
    }
}

#[derive(Debug)]
pub enum OrderValidToError {
    Insufficient,
    Excessive,
}

/// Retrieves the quote for an order that is being created
///
/// This works by first trying to find an existing quote, and then falling back
/// to calculating a brand new one if none can be found.
#[instrument(skip_all)]
pub async fn get_or_create_quote(
    quoter: &dyn OrderQuoting,
    quote_search_parameters: &QuoteSearchParameters,
    quote_id: Option<i64>,
) -> Result<Quote, ValidationError> {
    let quote = match quoter
        .find_quote(quote_id, quote_search_parameters.clone())
        .await
    {
        Ok(quote) => {
            tracing::debug!(quote_id =? quote.id, "found quote for order creation");
            quote
        }
        // We couldn't find a quote, so try computing a fresh quote to use
        // instead.
        Err(err) => {
            tracing::debug!(?err, "failed to find quote for order creation");
            let parameters = QuoteParameters {
                sell_token: quote_search_parameters.sell_token,
                buy_token: quote_search_parameters.buy_token,
                side: match quote_search_parameters.kind {
                    OrderKind::Buy => OrderQuoteSide::Buy {
                        buy_amount_after_fee: quote_search_parameters
                            .buy_amount
                            .try_into()
                            .map_err(|_| ValidationError::ZeroAmount)?,
                    },
                    OrderKind::Sell => OrderQuoteSide::Sell {
                        sell_amount: SellAmount::AfterFee {
                            value: quote_search_parameters
                                .sell_amount
                                .try_into()
                                .map_err(|_| ValidationError::ZeroAmount)?,
                        },
                    },
                },
                verification: quote_search_parameters.verification.clone(),
                signing_scheme: quote_search_parameters.signing_scheme,
                hook_gas: quote_search_parameters.hook_gas,
                fast_path: false,
                // Orders are only ever validated against verifying quoters.
                price_quality: PriceQuality::Verified,
                timeout: None, // let &dyn OrderQuoting chose default
            };

            let competition = quoter.calculate_quote(parameters.clone()).await?;
            let id = quoter
                .store_quote(competition.clone())
                .await
                .map_err(ValidationError::Other)?;
            let mut quote = competition.to_final_quote(&parameters);
            quote.id = Some(id);

            tracing::debug!(
                original_quote_id = ?quote_id,
                quote_id =? quote.id,
                "computed fresh quote for order creation"
            );
            quote
        }
    };

    Ok(quote)
}

/// Amounts used for market price checker.
#[derive(Debug)]
pub struct Amounts {
    pub sell: alloy::primitives::U256,
    pub buy: alloy::primitives::U256,
    pub fee: alloy::primitives::U256,
}

impl From<&model::order::Order> for Amounts {
    fn from(order: &model::order::Order) -> Self {
        Self {
            sell: order.data.sell_amount,
            buy: order.data.buy_amount,
            fee: order.data.fee_amount,
        }
    }
}

/// Checks whether or not an order's limit price is outside the market price
/// specified by the quote.
pub fn is_order_outside_market_price(
    order: &Amounts,
    quote: &Amounts,
    kind: model::order::OrderKind,
) -> bool {
    let check = move || match kind {
        OrderKind::Buy => Some(
            order.sell.widening_mul::<256, 4, 512, 8>(quote.buy)
                < (quote.sell + quote.fee).widening_mul::<256, 4, 512, 8>(order.buy),
        ),
        OrderKind::Sell => {
            let quote_buy = quote
                .buy
                .checked_sub(quote.fee.checked_mul(quote.buy)?.checked_div(quote.sell)?)?;
            Some(
                order.sell.widening_mul::<256, 4, 512, 8>(quote_buy)
                    < quote.sell.widening_mul::<256, 4, 512, 8>(order.buy),
            )
        }
    };

    check().unwrap_or(true)
}

pub struct InvalidSigningScheme;

pub fn convert_signing_scheme_into_quote_signing_scheme(
    scheme: SigningScheme,
    order_placement_via_api: bool,
    verification_gas_limit: u64,
) -> Result<QuoteSigningScheme, InvalidSigningScheme> {
    match (order_placement_via_api, scheme) {
        (true, SigningScheme::Eip712) => Ok(QuoteSigningScheme::Eip712),
        (true, SigningScheme::EthSign) => Ok(QuoteSigningScheme::EthSign),
        (false, SigningScheme::Eip712) => Err(InvalidSigningScheme),
        (false, SigningScheme::EthSign) => Err(InvalidSigningScheme),
        (order_placement_via_api, SigningScheme::PreSign) => Ok(QuoteSigningScheme::PreSign {
            onchain_order: !order_placement_via_api,
        }),
        (order_placement_via_api, SigningScheme::Eip1271) => Ok(QuoteSigningScheme::Eip1271 {
            onchain_order: !order_placement_via_api,
            verification_gas_limit,
        }),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            order_creation_simulation::MockOrderSimulating,
            order_quoting::{
                FindQuoteError,
                MockOrderQuoting,
                QuoteCompetition,
                QuoteCompetitionMetadata,
                QuoteRequest,
                QuoteResponse,
            },
        },
        account_balances::MockBalanceFetching,
        alloy::{
            primitives::{Address, U160, U256, address, b256},
            providers::{Provider, ProviderBuilder, mock::Asserter},
            signers::local::PrivateKeySigner,
        },
        maplit::hashset,
        mockall::predicate::{always, eq},
        model::{
            quote::default_verification_gas_limit,
            signature::{EcdsaSignature, EcdsaSigningScheme},
        },
        number::nonzero::NonZeroU256,
        serde_json::json,
        signature_validator::MockSignatureValidating,
    };

    /// Volume fees from no rules: no order pays one.
    fn no_volume_fees() -> Arc<FeeEngineVolumeFees> {
        Arc::new(
            FeeEngineVolumeFees::new(
                &configs::test_util::TestDefault::test_default(),
                crate::fee_engine::UsdReferenceToken {
                    address: Address::ZERO,
                    decimals: 6,
                },
                chain::Chain::Mainnet,
                Address::ZERO,
                false,
            )
            .unwrap(),
        )
    }

    const DEFAULT_ORDER_SIM_TIMEOUT: Duration = Duration::from_secs(2);

    /// Wrapper validator whose RPC calls all fail, so it's only usable with
    /// orders that don't specify any wrappers.
    fn wrapper_validator() -> order_validation::wrappers::Validator {
        order_validation::wrappers::Validator::new(
            contracts::GPv2AllowListAuthentication::Instance::new(
                Address::repeat_byte(0xaa),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Address::repeat_byte(0x90),
        )
    }

    #[tokio::test]
    async fn hash_app_data_keeps_full_document_for_simulation() {
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validity_configuration = OrderValidPeriodConfiguration {
            min: Duration::from_secs(1),
            max: Duration::from_secs(200),
        };
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));

        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::from_set(Default::default())),
            validity_configuration,
            false,
            DenyListedTokens::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(MockOrderQuoting::new()),
            Arc::new(MockBalanceFetching::new()),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        // App data with a pre-hook (a gasless approval, the shape that surfaced
        // this bug), submitted as a bare hash plus a full-app-data override.
        let full = r#"{"version":"1.1.0","appCode":"test","metadata":{"hooks":{"pre":[{"target":"0x0000000000000000000000000000000000000001","callData":"0x12345678","gasLimit":"21000"}]}}}"#;

        let app_data = validator
            .validate_app_data(
                &OrderCreationAppData::Hash {
                    hash: Default::default(),
                },
                &Some(full.to_string()),
            )
            .await
            .unwrap();

        // The `Hash` branch used to hardcode the document to `"{}"`, which made
        // the order creation simulator re-parse empty app data and drop the
        // hooks. The document must survive.
        assert_ne!(app_data.inner.document, "{}");

        // Re-parsing the kept document, as the simulator does, must still yield
        // the pre-hook.
        let reparsed = validator
            .validate_app_data(
                &OrderCreationAppData::Full {
                    full: app_data.inner.document.clone(),
                },
                &None,
            )
            .await
            .unwrap();
        assert!(!reparsed.interactions.pre.is_empty());
    }

    #[tokio::test]
    async fn pre_validate_err() {
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let native_token_address = *native_token.address();
        let validity_configuration = OrderValidPeriodConfiguration {
            min: Duration::from_secs(1),
            max: Duration::from_secs(200),
        };
        let banned_users = hashset![Address::from(U160::from(1))];
        let legit_valid_to =
            time::now_in_epoch_seconds() + validity_configuration.min.as_secs() as u32 + 2;
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::from_set(banned_users)),
            validity_configuration,
            false,
            DenyListedTokens::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(MockOrderQuoting::new()),
            Arc::new(MockBalanceFetching::new()),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    owner: Address::with_last_byte(1),
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::Forbidden)
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    receiver: Receiver::new(Address::with_last_byte(1)),
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::Forbidden)
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    buy_token_balance: BuyTokenDestination::Internal,
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::UnsupportedBuyTokenDestination(
                BuyTokenDestination::Internal
            ))
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    sell_token_balance: SellTokenSource::Internal,
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::UnsupportedSellTokenSource(
                SellTokenSource::Internal
            ))
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    sell_token_balance: SellTokenSource::External,
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::UnsupportedSellTokenSource(
                SellTokenSource::External
            ))
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    valid_to: legit_valid_to + validity_configuration.max.as_secs() as u32 + 1,
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::ValidTo(
                OrderValidToError::Excessive,
            ))
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    valid_to: legit_valid_to,
                    buy_token: Address::with_last_byte(2),
                    sell_token: Address::with_last_byte(2),
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::SameBuyAndSellToken)
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    valid_to: legit_valid_to,
                    buy_token: BUY_ETH_ADDRESS,
                    sell_token: native_token_address,
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::SameBuyAndSellToken)
        );
        std::assert_matches!(
            validator
                .partial_validate(PreOrderData {
                    valid_to: legit_valid_to,
                    sell_token: BUY_ETH_ADDRESS,
                    ..Default::default()
                })
                .await,
            Err(PartialValidationError::InvalidNativeSellToken)
        );
    }

    #[tokio::test]
    async fn pre_validate_ok() {
        let native_token =
            WETH9::Instance::new(Address::repeat_byte(0xef), ethrpc::mock::web3().provider);
        let validity_configuration = OrderValidPeriodConfiguration {
            min: Duration::from_secs(1),
            max: Duration::from_secs(200),
        };

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            validity_configuration,
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(MockOrderQuoting::new()),
            Arc::new(MockBalanceFetching::new()),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );
        let order = || PreOrderData {
            valid_to: time::now_in_epoch_seconds()
                + validity_configuration.min.as_secs() as u32
                + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            ..Default::default()
        };

        assert!(validator.partial_validate(order()).await.is_ok());
        assert!(
            validator
                .partial_validate(PreOrderData {
                    valid_to: u32::MAX,
                    signing_scheme: SigningScheme::PreSign,
                    ..order()
                })
                .await
                .is_ok()
        );
        assert!(
            validator
                .partial_validate(PreOrderData {
                    partially_fillable: true,
                    owner: Address::with_last_byte(0x42),
                    ..order()
                })
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn pre_validate_same_tokens_allow_sell() {
        let native_token =
            WETH9::Instance::new(Address::repeat_byte(0xef), ethrpc::mock::web3().provider);
        let validity_configuration = OrderValidPeriodConfiguration {
            min: Duration::from_secs(1),
            max: Duration::from_secs(200),
        };

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let validator = OrderValidator::new(
            native_token.clone(),
            Arc::new(order_validation::banned::Users::none()),
            validity_configuration,
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(MockOrderQuoting::new()),
            Arc::new(MockBalanceFetching::new()),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::AllowSell,
            no_volume_fees(),
            wrapper_validator(),
        );

        let order = || PreOrderData {
            buy_token: Address::with_last_byte(2),
            sell_token: Address::with_last_byte(2),
            valid_to: time::now_in_epoch_seconds()
                + validity_configuration.min.as_secs() as u32
                + 2,
            ..Default::default()
        };

        assert!(matches!(
            dbg!(
                validator
                    .partial_validate(PreOrderData {
                        kind: OrderKind::Buy,
                        ..order()
                    })
                    .await
            ),
            Err(PartialValidationError::SameBuyAndSellToken)
        ));

        assert!(
            dbg!(
                validator
                    .partial_validate(PreOrderData {
                        kind: OrderKind::Sell,
                        ..order()
                    })
                    .await
            )
            .is_ok()
        );

        let native_order = || PreOrderData {
            buy_token: BUY_ETH_ADDRESS,
            sell_token: *native_token.address(),
            valid_to: time::now_in_epoch_seconds()
                + validity_configuration.min.as_secs() as u32
                + 2,
            ..Default::default()
        };

        assert!(matches!(
            validator
                .partial_validate(PreOrderData {
                    kind: OrderKind::Buy,
                    ..native_order()
                })
                .await,
            Err(PartialValidationError::SameBuyAndSellToken)
        ));

        assert!(
            validator
                .partial_validate(PreOrderData {
                    kind: OrderKind::Sell,
                    ..native_order()
                })
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn pre_validate_same_tokens_allow() {
        let native_token =
            WETH9::Instance::new(Address::repeat_byte(0xef), ethrpc::mock::web3().provider);
        let validity_configuration = OrderValidPeriodConfiguration {
            min: Duration::from_secs(1),
            max: Duration::from_secs(200),
        };

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let validator = OrderValidator::new(
            native_token.clone(),
            Arc::new(order_validation::banned::Users::none()),
            validity_configuration,
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(MockOrderQuoting::new()),
            Arc::new(MockBalanceFetching::new()),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Allow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let valid_to =
            time::now_in_epoch_seconds() + validity_configuration.min.as_secs() as u32 + 2;

        // `Allow` permits same-token orders of either side. The second pair is
        // the native-equivalent case:
        // `validate_same_sell_and_buy_token` treats selling
        // WETH for `BUY_ETH_ADDRESS` (native ETH) as a sell==buy order. The
        // rejection side is covered by `pre_validate_err` (Disallow)
        // and `pre_validate_same_tokens_allow_sell` (AllowSell).
        for (sell_token, buy_token) in [
            (Address::with_last_byte(2), Address::with_last_byte(2)),
            (*native_token.address(), BUY_ETH_ADDRESS),
        ] {
            for kind in [OrderKind::Buy, OrderKind::Sell] {
                assert!(
                    validator
                        .partial_validate(PreOrderData {
                            kind,
                            sell_token,
                            buy_token,
                            valid_to,
                            ..Default::default()
                        })
                        .await
                        .is_ok()
                );
            }
        }
    }

    #[tokio::test]
    async fn enforces_minimum_validity_window() {
        let mut order_quoter = MockOrderQuoting::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        let mut balance_fetcher = MockBalanceFetching::new();
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));
        let mut signature_validating = MockSignatureValidating::new();
        signature_validating
            .expect_validate_signature_and_get_additional_gas()
            .never();
        let hooks = HooksTrampoline::Instance::new(
            Address::from([0xcf; 20]),
            ProviderBuilder::new()
                .connect_mocked_client(Asserter::new())
                .erased(),
        );
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration {
                min: Duration::from_secs(60),
                max: Duration::from_secs(200),
            },
            false,
            Default::default(),
            hooks,
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(signature_validating),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            1,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        )
        .with_canonical_batch_interval(Some(Duration::from_secs(60).try_into().unwrap()));

        let now = time::now_in_epoch_seconds();
        let plain = |valid_to: u32| OrderCreation {
            valid_to,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            fee_amount: alloy::primitives::U256::from(0),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let delayed = |valid_from: u32, valid_to: u32| OrderCreation {
            app_data: OrderCreationAppData::Full {
                full: json!({ "metadata": { "validFrom": valid_from } }).to_string(),
            },
            ..plain(valid_to)
        };
        let validate = async |creation| {
            validator
                .validate_and_construct_order(
                    creation,
                    &Default::default(),
                    Default::default(),
                    None,
                )
                .await
        };

        // No `valid_from`: the window is measured from `now`.
        std::assert_matches!(
            validate(plain(now + 30)).await,
            Err(ValidationError::Partial(PartialValidationError::ValidTo(
                OrderValidToError::Insufficient
            )))
        );
        validate(plain(now + 150)).await.unwrap();

        // With `valid_from`: the window is measured from `valid_from`, so a
        // far-future `valid_to` doesn't help.
        std::assert_matches!(
            validate(delayed(now + 50, now + 90)).await,
            Err(ValidationError::InvalidValidFrom)
        );
        // A user-set `valid_from` is respected.
        let (order, _) = validate(delayed(now + 50, now + 150)).await.unwrap();
        assert_eq!(order.metadata.valid_from, Some(now + 50));

        // Fast-path orders never carry `valid_from` at placement — the
        // autopilot's fast-path handler owns that field. See
        // `crates/autopilot/src/fast_path.rs`.
        let fast_path = OrderCreation {
            app_data: OrderCreationAppData::Full {
                full: json!({ "metadata": { "enableFastPath": true } }).to_string(),
            },
            ..plain(now + 150)
        };
        let (order, _) = validate(fast_path).await.unwrap();
        assert!(order.metadata.valid_from.is_none());
        assert!(order.metadata.fast_path);
        assert!(!order.metadata.wait_for_cow);

        let both = OrderCreation {
            app_data: OrderCreationAppData::Full {
                full: json!({ "metadata": { "enableFastPath": true, "validFrom": now + 50 } })
                    .to_string(),
            },
            ..plain(now + 150)
        };
        std::assert_matches!(
            validate(both).await,
            Err(ValidationError::AppData(AppDataValidationError::Invalid(_)))
        );

        // Wait-for-CoW orders are flagged as such, with no `valid_from` and
        // not fast-path. The next batch starts within 60s, so a `valid_to`
        // 150s from now leaves the 60s minimum validity after it.
        let with_metadata = |metadata: serde_json::Value| OrderCreation {
            app_data: OrderCreationAppData::Full {
                full: json!({ "metadata": metadata }).to_string(),
            },
            ..plain(now + 150)
        };
        let (order, _) = validate(with_metadata(json!({ "enableWaitForCow": true })))
            .await
            .unwrap();
        assert!(order.metadata.valid_from.is_none());
        assert!(!order.metadata.fast_path);
        assert!(order.metadata.wait_for_cow);

        // The order must stay valid for the minimum validity period after the
        // next batch starts.
        let valid_until = |valid_to: u32| OrderData {
            valid_to,
            ..Default::default()
        };
        let between_batches = 6_010;
        std::assert_matches!(
            validator
                .check_valid_through_next_canonical_batch(&valid_until(6_119), between_batches),
            Err(ValidationError::InsufficientValidToForCanonicalBatch)
        );
        validator
            .check_valid_through_next_canonical_batch(&valid_until(6_120), between_batches)
            .unwrap();
        // Placed exactly at a batch time, the order can join that batch.
        validator
            .check_valid_through_next_canonical_batch(&valid_until(6_120), 6_060)
            .unwrap();

        // ...and are mutually exclusive with the other execution modes.
        for conflicting in [
            json!({ "enableWaitForCow": true, "enableFastPath": true }),
            json!({ "enableWaitForCow": true, "validFrom": now + 50 }),
        ] {
            std::assert_matches!(
                validate(with_metadata(conflicting)).await,
                Err(ValidationError::AppData(AppDataValidationError::Invalid(_)))
            );
        }

        // Without canonical batches, wait-for-CoW orders are rejected.
        let without_batches = validator.with_canonical_batch_interval(None);
        std::assert_matches!(
            without_batches
                .validate_and_construct_order(
                    with_metadata(json!({ "enableWaitForCow": true })),
                    &Default::default(),
                    Default::default(),
                    None,
                )
                .await,
            Err(ValidationError::AppData(
                AppDataValidationError::WaitForCowDisabled
            ))
        );
    }

    #[tokio::test]
    async fn rejects_wait_for_cow_orders_before_simulating_or_quoting() {
        // The mocks have no expectations, so any call to them fails the test.
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration {
                min: Duration::from_secs(60),
                max: Duration::from_secs(200),
            },
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(MockOrderQuoting::new()),
            Arc::new(MockBalanceFetching::new()),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(MockLimitOrderCounting::new()),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        )
        .with_canonical_batch_interval(Some(Duration::from_secs(60).try_into().unwrap()));
        let now = time::now_in_epoch_seconds();
        let order = |valid_to| OrderCreation {
            valid_to,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: json!({ "metadata": { "enableWaitForCow": true } }).to_string(),
            },
            ..Default::default()
        };
        let validate = async |validator: &OrderValidator, valid_to| {
            validator
                .validate_and_construct_order(
                    order(valid_to),
                    &Default::default(),
                    Default::default(),
                    None,
                )
                .await
        };

        // Expires before the minimum validity after any next batch.
        std::assert_matches!(
            validate(&validator, now + 59).await,
            Err(ValidationError::InsufficientValidToForCanonicalBatch)
        );

        // Presign orders can't wait for a batch.
        let presign = OrderCreation {
            from: Some(Address::with_last_byte(3)),
            signature: Signature::PreSign,
            ..order(now + 100)
        };
        std::assert_matches!(
            validator
                .validate_and_construct_order(
                    presign,
                    &Default::default(),
                    Default::default(),
                    None
                )
                .await,
            Err(ValidationError::WaitForCowPreSignUnsupported)
        );

        // Passes the other cheap checks, so the rejection must come before
        // the expensive ones.
        let without_batches = validator.with_canonical_batch_interval(None);
        std::assert_matches!(
            validate(&without_batches, now + 100).await,
            Err(ValidationError::AppData(
                AppDataValidationError::WaitForCowDisabled
            ))
        );
        // Quote requests only validate the app data, so they are rejected too.
        std::assert_matches!(
            without_batches
                .validate_app_data(&order(now + 100).app_data, &None)
                .await
                .err(),
            Some(AppDataValidationError::WaitForCowDisabled)
        );
    }

    #[tokio::test]
    async fn post_validate_ok() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));

        let mut signature_validating = MockSignatureValidating::new();
        signature_validating
            .expect_validate_signature_and_get_additional_gas()
            .never();
        let signature_validating = Arc::new(signature_validating);

        let max_limit_orders_per_user = 1;

        let hooks = HooksTrampoline::Instance::new(
            Address::from([0xcf; 20]),
            ProviderBuilder::new()
                .connect_mocked_client(Asserter::new())
                .erased(),
        );

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration {
                min: Duration::from_secs(1),
                max: Duration::from_secs(200),
            },
            false,
            Default::default(),
            hooks.clone(),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            signature_validating,
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            max_limit_orders_per_user,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let creation = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            fee_amount: alloy::primitives::U256::from(0),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        validator
            .validate_and_construct_order(
                creation.clone(),
                &Default::default(),
                Default::default(),
                None,
            )
            .await
            .unwrap();

        let domain_separator = DomainSeparator::default();
        let creation = OrderCreation {
            from: Some(Address::repeat_byte(1)),
            signature: Signature::Eip1271(vec![1, 2, 3]),
            app_data: OrderCreationAppData::Full {
                full: json!({
                    "metadata": {
                        "hooks": {
                            "pre": [
                                {
                                    "target": "0x1111111111111111111111111111111111111111",
                                    "callData": "0x112233",
                                    "gasLimit": "42",
                                }
                            ],
                            "post": [
                                {
                                    "target": "0x2222222222222222222222222222222222222222",
                                    "callData": "0x112233",
                                    "gasLimit": "42",
                                }
                            ],
                        },
                    },
                })
                .to_string(),
            },
            ..creation
        };
        let order_hash = hashed_eip712_message(&domain_separator, &creation.data().hash_struct());

        let pre_interactions = vec![InteractionData {
            target: *hooks.address(),
            value: alloy::primitives::U256::ZERO,
            call_data: hooks
                .execute(vec![
                    (HooksTrampoline::HooksTrampoline::Hook {
                        target: address!("1111111111111111111111111111111111111111"),
                        callData: alloy::primitives::Bytes::from(vec![0x11, 0x22, 0x33]),
                        gasLimit: alloy::primitives::U256::from(42),
                    }),
                ])
                .calldata()
                .to_vec(),
        }];

        let mut signature_validator = MockSignatureValidating::new();
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .with(eq(SignatureCheck::new(
                creation.from.unwrap(),
                order_hash.0,
                vec![1, 2, 3],
                pre_interactions.clone(),
                None,
            )))
            .returning(|_| Ok(0u64));

        let validator = OrderValidator {
            signature_validator: Arc::new(signature_validator),
            ..validator
        };

        assert!(
            validator
                .validate_and_construct_order(
                    creation.clone(),
                    &domain_separator,
                    Default::default(),
                    None
                )
                .await
                .is_ok()
        );

        let mut signature_validator = MockSignatureValidating::new();
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .with(eq(SignatureCheck::new(
                creation.from.unwrap(),
                order_hash.0,
                vec![1, 2, 3],
                pre_interactions.clone(),
                None,
            )))
            .returning(|_| Err(SignatureValidationError::Invalid));

        let validator = OrderValidator {
            signature_validator: Arc::new(signature_validator),
            eip1271_skip_creation_validation: true,
            ..validator
        };

        assert!(
            validator
                .validate_and_construct_order(
                    creation.clone(),
                    &domain_separator,
                    Default::default(),
                    None
                )
                .await
                .is_ok()
        );

        let creation_ = OrderCreation {
            fee_amount: alloy::primitives::U256::ZERO,
            ..creation.clone()
        };
        let (order, _) = validator
            .validate_and_construct_order(creation_, &domain_separator, Default::default(), None)
            .await
            .unwrap();
        assert!(order.metadata.quote.is_some());

        let creation_ = OrderCreation {
            fee_amount: alloy::primitives::U256::ZERO,
            partially_fillable: true,
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..creation
        };
        let (order, _) = validator
            .validate_and_construct_order(creation_, &domain_separator, Default::default(), None)
            .await
            .unwrap();
        assert!(order.metadata.quote.is_some());
    }

    #[tokio::test]
    async fn post_validate_too_many_limit_orders() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter.expect_find_quote().returning(|_, _| {
            Ok(Quote {
                id: None,
                data: Default::default(),
                sell_amount: alloy::primitives::U256::from(1),
                buy_amount: alloy::primitives::U256::from(1),
                fee_amount: Default::default(),
            })
        });
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));

        let mut signature_validating = MockSignatureValidating::new();
        signature_validating
            .expect_validate_signature_and_get_additional_gas()
            .never();
        let signature_validating = Arc::new(signature_validating);

        const MAX_LIMIT_ORDERS_PER_USER: u64 = 2;

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter
            .expect_count()
            .returning(|_| Ok(MAX_LIMIT_ORDERS_PER_USER));

        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration {
                min: Duration::from_secs(1),
                max: Duration::from_secs(200),
            },
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            signature_validating,
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            MAX_LIMIT_ORDERS_PER_USER,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let creation = OrderCreation {
            valid_to: model::time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(10),
            sell_amount: alloy::primitives::U256::from(1),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let res = validator
            .validate_and_construct_order(
                creation.clone(),
                &Default::default(),
                Default::default(),
                None,
            )
            .await;
        assert!(
            matches!(res, Err(ValidationError::TooManyLimitOrders)),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn post_limit_does_not_apply_to_in_market_orders() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));

        let mut signature_validating = MockSignatureValidating::new();
        signature_validating
            .expect_validate_signature_and_get_additional_gas()
            .never();
        let signature_validating = Arc::new(signature_validating);

        const MAX_LIMIT_ORDERS_PER_USER: u64 = 2;

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter
            .expect_count()
            .returning(|_| Ok(MAX_LIMIT_ORDERS_PER_USER));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            signature_validating,
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            MAX_LIMIT_ORDERS_PER_USER,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let creation = OrderCreation {
            valid_to: model::time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        assert!(
            validator
                .validate_and_construct_order(
                    creation.clone(),
                    &Default::default(),
                    Default::default(),
                    None,
                )
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn post_validate_err_zero_amount() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );
        let order = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(0),
            sell_amount: alloy::primitives::U256::from(0),
            fee_amount: alloy::primitives::U256::from(1),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let result = validator
            .validate_and_construct_order(order, &Default::default(), Default::default(), None)
            .await;
        assert!(matches!(result, Err(ValidationError::ZeroAmount)));
    }

    #[tokio::test]
    async fn post_validate_err_wrong_owner() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let order = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            fee_amount: alloy::primitives::U256::from(1),
            from: Some(Default::default()),
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let result = validator
            .validate_and_construct_order(order, &Default::default(), Default::default(), None)
            .await;
        assert!(matches!(result, Err(ValidationError::WrongOwner(_))));
    }

    #[tokio::test]
    async fn post_validate_err_unsupported_token() {
        let mut order_quoter = MockOrderQuoting::new();
        let deny_listed_tokens = DenyListedTokens::new(vec![Address::with_last_byte(1)]);
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));

        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            deny_listed_tokens,
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(MockSignatureValidating::new()),
            passing_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let order = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            fee_amount: alloy::primitives::U256::ZERO,
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let result = validator
            .validate_and_construct_order(order, &Default::default(), Default::default(), None)
            .await;
        dbg!(&result);
        assert!(matches!(
            result,
            Err(ValidationError::Partial(
                PartialValidationError::UnsupportedToken { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn post_validate_err_insufficient_balance() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Err(TransferSimulationError::InsufficientBalance));
        balance_fetcher
            .expect_allowance()
            .returning(|_, _, _| Ok(alloy::primitives::U256::ZERO));
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(MockSignatureValidating::new()),
            unavailable_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let order = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            fee_amount: alloy::primitives::U256::ZERO,
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let result = validator
            .validate_and_construct_order(order, &Default::default(), Default::default(), None)
            .await;
        dbg!(&result);
        assert!(matches!(result, Err(ValidationError::InsufficientBalance)));
    }

    #[tokio::test]
    async fn accepts_zero_balance_order_with_sufficient_existing_approval() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));

        // The account holds no balance ...
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Err(TransferSimulationError::InsufficientBalance));
        // ... but a pre-existing on-chain approval already covers the sell
        // amount, so the order is accepted (it stays unfillable until
        // the account is funded).
        balance_fetcher
            .expect_allowance()
            .returning(|_, _, _| Ok(alloy::primitives::U256::from(1)));

        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(MockSignatureValidating::new()),
            unavailable_order_simulator(),
            Arc::new(limit_order_counter),
            1,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let order = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: U256::ONE,
            sell_amount: U256::ONE,
            fee_amount: U256::ZERO,
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        validator
            .validate_and_construct_order(order, &Default::default(), Default::default(), None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn post_validate_err_invalid_eip1271_signature() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        let mut signature_validator = MockSignatureValidating::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .returning(|_| Err(SignatureValidationError::Invalid));
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(signature_validator),
            unavailable_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let creation = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            sell_amount: alloy::primitives::U256::from(1),
            fee_amount: alloy::primitives::U256::ZERO,
            from: Some(Address::repeat_byte(1)),
            signature: Signature::Eip1271(vec![1, 2, 3]),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        };
        let domain = DomainSeparator::default();

        assert!(matches!(
            validator
                .validate_and_construct_order(creation.clone(), &domain, Default::default(), None)
                .await
                .unwrap_err(),
            ValidationError::InvalidEip1271Signature(hash)
                if hash.0 == signature::hashed_eip712_message(&domain, &creation.data().hash_struct()),
        ));
    }

    #[tokio::test]
    async fn allows_insufficient_allowance_and_balance_for_presign_orders() {
        async fn assert_allows_failed_transfer(
            create_error: impl Fn() -> TransferSimulationError + Send + 'static,
            is_expected_error: impl Fn(ValidationError) -> bool,
        ) {
            let mut order_quoter = MockOrderQuoting::new();
            let mut balance_fetcher = MockBalanceFetching::new();
            order_quoter
                .expect_find_quote()
                .returning(|_, _| Ok(Default::default()));
            balance_fetcher
                .expect_can_transfer()
                .returning(move |_, _| Err(create_error()));
            balance_fetcher
                .expect_allowance()
                .returning(|_, _, _| Ok(U256::ZERO));
            let mut limit_order_counter = MockLimitOrderCounting::new();
            limit_order_counter.expect_count().returning(|_| Ok(0u64));
            let native_token =
                WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
            let validator = OrderValidator::new(
                native_token,
                Arc::new(order_validation::banned::Users::none()),
                OrderValidPeriodConfiguration::any(),
                false,
                Default::default(),
                HooksTrampoline::Instance::new(
                    Address::from([0xcf; 20]),
                    ProviderBuilder::new()
                        .connect_mocked_client(Asserter::new())
                        .erased(),
                ),
                Arc::new(order_quoter),
                Arc::new(balance_fetcher),
                Arc::new(MockSignatureValidating::new()),
                unavailable_order_simulator(),
                Arc::new(limit_order_counter),
                0,
                Default::default(),
                u64::MAX,
                SameTokensPolicy::Disallow,
                no_volume_fees(),
                wrapper_validator(),
            );

            let order = OrderCreation {
                valid_to: u32::MAX,
                sell_token: Address::with_last_byte(1),
                sell_amount: alloy::primitives::U256::from(1),
                buy_token: Address::with_last_byte(2),
                buy_amount: alloy::primitives::U256::from(1),
                app_data: OrderCreationAppData::Full {
                    full: "{}".to_string(),
                },
                ..Default::default()
            };

            for signing_scheme in [EcdsaSigningScheme::Eip712, EcdsaSigningScheme::EthSign] {
                let err = validator
                    .validate_and_construct_order(
                        order.clone().sign(
                            signing_scheme,
                            &Default::default(),
                            &PrivateKeySigner::from_bytes(&b256!(
                                "0000000000000000000000000000000000000000000000000000000000000001"
                            ))
                            .unwrap(),
                        ),
                        &Default::default(),
                        Default::default(),
                        None,
                    )
                    .await
                    .unwrap_err();
                assert!(is_expected_error(err));
            }

            let order = OrderCreation {
                signature: Signature::PreSign,
                from: Some(Default::default()),
                ..order
            };
            validator
                .validate_and_construct_order(order, &Default::default(), Default::default(), None)
                .await
                .unwrap();
        }

        assert_allows_failed_transfer(
            || TransferSimulationError::InsufficientAllowance,
            |e| matches!(e, ValidationError::InsufficientAllowance),
        )
        .await;
        assert_allows_failed_transfer(
            || TransferSimulationError::InsufficientBalance,
            |e| matches!(e, ValidationError::InsufficientBalance),
        )
        .await;
    }

    #[tokio::test]
    async fn allows_insufficient_balance_for_orders_with_sufficient_flashloan_hint() {
        let mut order_quoter = MockOrderQuoting::new();
        let mut balance_fetcher = MockBalanceFetching::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Err(TransferSimulationError::InsufficientBalance));
        balance_fetcher
            .expect_allowance()
            .returning(|_, _, _| Ok(U256::ZERO));
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(MockSignatureValidating::new()),
            unavailable_order_simulator(),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        // Test with flashloan hint that covers the sell amount
        let order_with_sufficient_flashloan = OrderCreation {
            valid_to: u32::MAX,
            sell_token: Address::with_last_byte(1),
            sell_amount: alloy::primitives::U256::from(100),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            app_data: OrderCreationAppData::Full {
                full: r#"{
                    "metadata": {
                        "flashloan": {
                            "liquidityProvider": "0x1111111111111111111111111111111111111111",
                            "protocolAdapter": "0x2222222222222222222222222222222222222222",
                            "receiver": "0x0000000000000000000000000000000000000000",
                            "token": "0x0100000000000000000000000000000000000000",
                            "amount": "150"
                        }
                    }
                }"#
                .to_string(),
            },
            signature: Signature::PreSign,
            from: Some(Default::default()),
            ..Default::default()
        };

        // This should succeed because the flashloan amount (150) >= sell amount
        // (100)
        validator
            .validate_and_construct_order(
                order_with_sufficient_flashloan,
                &Default::default(),
                Default::default(),
                None,
            )
            .await
            .unwrap();

        // Test with flashloan hint that doesn't cover the sell amount
        let order_with_insufficient_flashloan = OrderCreation {
            valid_to: u32::MAX,
            sell_token: Address::with_last_byte(1),
            sell_amount: alloy::primitives::U256::from(100),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            app_data: OrderCreationAppData::Full {
                full: r#"{
                    "metadata": {
                        "flashloan": {
                            "liquidityProvider": "0x1111111111111111111111111111111111111111",
                            "receiver": "0x2222222222222222222222222222222222222222",
                            "protocolAdapter": "0x3333333333333333333333333333333333333333",
                            "token": "0x0100000000000000000000000000000000000000",
                            "amount": "50"
                        }
                    }
                }"#
                .to_string(),
            },
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            ..Default::default()
        };

        // This should fail because the flashloan amount (50) < sell amount
        // (100)
        let result = validator
            .validate_and_construct_order(
                order_with_insufficient_flashloan,
                &Default::default(),
                Default::default(),
                None,
            )
            .await;
        assert!(matches!(result, Err(ValidationError::InsufficientBalance)));

        // Test with flashloan hint for different token
        let order_with_wrong_token_flashloan = OrderCreation {
            valid_to: u32::MAX,
            sell_token: Address::with_last_byte(1),
            sell_amount: alloy::primitives::U256::from(100),
            buy_token: Address::with_last_byte(2),
            buy_amount: alloy::primitives::U256::from(1),
            app_data: OrderCreationAppData::Full {
                full: r#"{
                    "metadata": {
                        "flashloan": {
                            "liquidityProvider": "0x1111111111111111111111111111111111111111",
                            "receiver": "0x2222222222222222222222222222222222222222",
                            "protocolAdapter": "0x3333333333333333333333333333333333333333",
                            "token": "0x0300000000000000000000000000000000000000",
                            "amount": "150"
                        }
                    }
                }"#
                .to_string(),
            },
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            ..Default::default()
        };

        // This should fail because the flashloan token doesn't match the sell
        // token
        let result = validator
            .validate_and_construct_order(
                order_with_wrong_token_flashloan,
                &Default::default(),
                Default::default(),
                None,
            )
            .await;
        assert!(matches!(result, Err(ValidationError::InsufficientBalance)));
    }

    #[tokio::test]
    async fn get_quote_find_by_id() {
        let mut order_quoter = MockOrderQuoting::new();
        let quote_search_parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            sell_amount: alloy::primitives::U256::from(3),
            buy_amount: alloy::primitives::U256::from(4),
            fee_amount: alloy::primitives::U256::from(0),
            kind: OrderKind::Buy,
            signing_scheme: QuoteSigningScheme::Eip1271 {
                onchain_order: true,
                verification_gas_limit: default_verification_gas_limit(),
            },
            hook_gas: 0,
            verification: Verification {
                from: Address::from([0xf0; 20]),
                ..Default::default()
            },
            fast_path: false,
        };
        let quote_data = Quote {
            fee_amount: alloy::primitives::U256::from(6),
            ..Default::default()
        };
        let quote_id = Some(42);
        order_quoter
            .expect_find_quote()
            .with(eq(quote_id), eq(quote_search_parameters.clone()))
            .returning(move |_, _| Ok(quote_data.clone()));

        let quote = get_or_create_quote(&order_quoter, &quote_search_parameters, quote_id)
            .await
            .unwrap();

        assert_eq!(
            quote,
            Quote {
                fee_amount: alloy::primitives::U256::from(6),
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn get_quote_calculates_fresh_quote_when_not_found() {
        let verification = Verification {
            from: Address::from([0xf0; 20]),
            ..Default::default()
        };

        let mut order_quoter = MockOrderQuoting::new();
        order_quoter
            .expect_find_quote()
            .with(eq(None), always())
            .returning(|_, _| Err(FindQuoteError::NotFound(None)));
        let quote_search_parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            sell_amount: alloy::primitives::U256::from(3),
            kind: OrderKind::Sell,
            verification: verification.clone(),
            ..Default::default()
        };
        // Craft a QuoteCompetition whose winner + metadata produce
        // fee_amount = 6 via `FeeParameters::fee()`
        // (gas_amount * gas_price / sell_token_price = 6 * 1 / 1).
        let competition = QuoteCompetition::new(
            QuoteRequest {
                kind: OrderKind::Sell,
                ..Default::default()
            },
            QuoteResponse {
                gas_amount: 6.,
                ..Default::default()
            },
            [],
            QuoteCompetitionMetadata {
                gas_price: 1.,
                sell_token_price: 1.,
                ..Default::default()
            },
        );
        order_quoter
            .expect_calculate_quote()
            .with(eq(QuoteParameters {
                sell_token: quote_search_parameters.sell_token,
                buy_token: quote_search_parameters.buy_token,
                side: OrderQuoteSide::Sell {
                    sell_amount: SellAmount::AfterFee {
                        value: NonZeroU256::new(quote_search_parameters.sell_amount).unwrap(),
                    },
                },
                verification,
                signing_scheme: QuoteSigningScheme::Eip712,
                hook_gas: 0,
                fast_path: false,
                price_quality: PriceQuality::Verified,
                timeout: None,
            }))
            .returning({
                let competition = competition.clone();
                move |_| Ok(competition.clone())
            });
        order_quoter
            .expect_store_quote()
            .with(eq(competition.clone()))
            .returning(|_| Ok(42));

        let quote = get_or_create_quote(&order_quoter, &quote_search_parameters, None)
            .await
            .unwrap();

        assert_eq!(
            quote,
            Quote {
                id: Some(42),
                data: competition.to_quote_data(),
                fee_amount: alloy::primitives::U256::from(6),
                ..Default::default()
            }
        );
    }

    #[test]
    fn detects_market_orders_buy() {
        let quote = Quote {
            sell_amount: alloy::primitives::U256::from(90),
            buy_amount: alloy::primitives::U256::from(100),
            fee_amount: alloy::primitives::U256::from(10),
            ..Default::default()
        };

        // at market price
        assert!(!is_order_outside_market_price(
            &Amounts {
                sell: alloy::primitives::U256::from(100),
                buy: alloy::primitives::U256::from(100),
                fee: alloy::primitives::U256::from(0),
            },
            &Amounts {
                sell: quote.sell_amount,
                buy: quote.buy_amount,
                fee: quote.fee_amount,
            },
            model::order::OrderKind::Buy,
        ));
        // willing to buy less than market price
        assert!(!is_order_outside_market_price(
            &Amounts {
                sell: alloy::primitives::U256::from(100),
                buy: alloy::primitives::U256::from(90),
                fee: alloy::primitives::U256::from(0),
            },
            &Amounts {
                sell: quote.sell_amount,
                buy: quote.buy_amount,
                fee: quote.fee_amount,
            },
            model::order::OrderKind::Buy,
        ));
        // wanting to buy more than market price
        assert!(is_order_outside_market_price(
            &Amounts {
                sell: alloy::primitives::U256::from(100),
                buy: alloy::primitives::U256::from(1000),
                fee: alloy::primitives::U256::from(0),
            },
            &Amounts {
                sell: quote.sell_amount,
                buy: quote.buy_amount,
                fee: quote.fee_amount,
            },
            model::order::OrderKind::Buy,
        ));
    }

    #[test]
    fn detects_market_orders_sell() {
        // 1 to 1 conversion
        let quote = Quote {
            sell_amount: alloy::primitives::U256::from(100),
            buy_amount: alloy::primitives::U256::from(100),
            fee_amount: alloy::primitives::U256::from(10),
            ..Default::default()
        };

        // at market price
        assert!(!is_order_outside_market_price(
            &Amounts {
                sell: alloy::primitives::U256::from(100),
                buy: alloy::primitives::U256::from(90),
                fee: alloy::primitives::U256::from(0),
            },
            &Amounts {
                sell: quote.sell_amount,
                buy: quote.buy_amount,
                fee: quote.fee_amount,
            },
            model::order::OrderKind::Sell,
        ));
        // willing to buy less than market price
        assert!(!is_order_outside_market_price(
            &Amounts {
                sell: alloy::primitives::U256::from(100),
                buy: alloy::primitives::U256::from(80),
                fee: alloy::primitives::U256::from(0),
            },
            &Amounts {
                sell: quote.sell_amount,
                buy: quote.buy_amount,
                fee: quote.fee_amount,
            },
            model::order::OrderKind::Sell,
        ));
        // wanting to buy more than market price
        assert!(is_order_outside_market_price(
            &Amounts {
                sell: alloy::primitives::U256::from(100),
                buy: alloy::primitives::U256::from(1000),
                fee: alloy::primitives::U256::from(0),
            },
            &Amounts {
                sell: quote.sell_amount,
                buy: quote.buy_amount,
                fee: quote.fee_amount,
            },
            model::order::OrderKind::Sell,
        ));
    }

    #[tokio::test]
    async fn validate_quote_find_by_id() {
        let mut order_quoter = MockOrderQuoting::new();
        let quote_search_parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            sell_amount: alloy::primitives::U256::from(3),
            buy_amount: alloy::primitives::U256::from(4),
            fee_amount: alloy::primitives::U256::from(0),
            kind: OrderKind::Buy,
            signing_scheme: QuoteSigningScheme::Eip1271 {
                onchain_order: false,
                verification_gas_limit: default_verification_gas_limit(),
            },
            hook_gas: 0,
            verification: Verification {
                from: Address::from([0xf0; 20]),
                receiver: Receiver::new(Address::from([0xf0; 20])),
                app_data: Arc::new("{}".to_string()),
            },
            fast_path: false,
        };
        let quote_id = Some(42);
        let quote_data = Quote {
            id: quote_id,
            ..Default::default()
        };
        order_quoter
            .expect_find_quote()
            .with(eq(quote_id), eq(quote_search_parameters.clone()))
            .returning(move |_, _| Ok(quote_data.clone()));

        let mut balance_fetcher = MockBalanceFetching::new();
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));

        let mut signature_validating = MockSignatureValidating::new();
        signature_validating
            .expect_validate_signature_and_get_additional_gas()
            .returning(|_| Ok(default_verification_gas_limit()));
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate().returning(|_, _, _| {
            Ok(SimulationSuccess {
                eip1271_signature_verification_gas: default_verification_gas_limit(),
            })
        });
        let mut limit_order_counter = MockLimitOrderCounting::new();
        let native_token = WETH9::Instance::new([0xef; 20].into(), ethrpc::mock::web3().provider);
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let validator = OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration {
                min: Duration::from_secs(1),
                max: Duration::from_secs(200),
            },
            false,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(signature_validating),
            order_simulator(sim),
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        );

        let creation = OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 10,
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            buy_amount: alloy::primitives::U256::from(4),
            sell_amount: alloy::primitives::U256::from(3),
            fee_amount: alloy::primitives::U256::from(0),
            signature: Signature::Eip1271(vec![1, 2, 3]),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            from: Some(Address::repeat_byte(0xf0)),
            receiver: Receiver::new(Address::repeat_byte(0xf0)),
            quote_id,
            ..Default::default()
        };
        let (_, returned_quote_id) = validator
            .validate_and_construct_order(
                creation.clone(),
                &Default::default(),
                Default::default(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(quote_id, returned_quote_id.and_then(|quote| quote.id));
    }

    fn make_1271_order_creation() -> OrderCreation {
        OrderCreation {
            valid_to: time::now_in_epoch_seconds() + 2,
            sell_token: Address::with_last_byte(1),
            buy_token: Address::with_last_byte(2),
            buy_amount: U256::ONE,
            sell_amount: U256::ONE,
            fee_amount: U256::ZERO,
            from: Some(Address::repeat_byte(1)),
            signature: Signature::Eip1271(vec![1, 2, 3]),
            app_data: OrderCreationAppData::Full {
                full: "{}".to_string(),
            },
            ..Default::default()
        }
    }

    fn order_simulator(sim: MockOrderSimulating) -> OrderSimulator {
        OrderSimulator {
            simulator: Arc::new(sim),
            timeout: DEFAULT_ORDER_SIM_TIMEOUT,
            ignore_legacy_checks_for_lenders: Default::default(),
            authoritative: true,
        }
    }

    /// The simulation only decides about flashloan orders from allowlisted
    /// lenders.
    fn non_authoritative_order_simulator(sim: MockOrderSimulating) -> OrderSimulator {
        OrderSimulator {
            authoritative: false,
            ..order_simulator(sim)
        }
    }

    /// Order simulator for tests whose outcome doesn't depend on the
    /// simulation.
    fn passing_order_simulator() -> OrderSimulator {
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate().returning(|_, _, _| {
            Ok(SimulationSuccess {
                eip1271_signature_verification_gas: 0,
            })
        });
        order_simulator(sim)
    }

    /// Order simulator that can't run, so the legacy checks decide.
    fn unavailable_order_simulator() -> OrderSimulator {
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate()
            .returning(|_, _, _| Err(OrderSimulationError::Infra(anyhow!("node unavailable"))));
        order_simulator(sim)
    }

    fn build_1271_validator(
        signature_validator: MockSignatureValidating,
        order_simulator: OrderSimulator,
        eip1271_skip_creation_validation: bool,
    ) -> OrderValidator {
        // The quote lookup and balance fetch are off the path under test
        // here. Stub them to always succeed so every test reaches the
        // EIP-1271 block without tripping earlier validation.
        let mut order_quoter = MockOrderQuoting::new();
        order_quoter
            .expect_find_quote()
            .returning(|_, _| Ok(Default::default()));
        let mut balance_fetcher = MockBalanceFetching::new();
        balance_fetcher
            .expect_can_transfer()
            .returning(|_, _| Ok(()));
        build_1271_validator_with(
            signature_validator,
            balance_fetcher,
            order_quoter,
            order_simulator,
            eip1271_skip_creation_validation,
        )
    }

    fn build_1271_validator_with(
        signature_validator: MockSignatureValidating,
        balance_fetcher: MockBalanceFetching,
        order_quoter: MockOrderQuoting,
        order_simulator: OrderSimulator,
        eip1271_skip_creation_validation: bool,
    ) -> OrderValidator {
        let mut limit_order_counter = MockLimitOrderCounting::new();
        limit_order_counter.expect_count().returning(|_| Ok(0u64));
        let native_token =
            WETH9::Instance::new(Address::repeat_byte(0xef), ethrpc::mock::web3().provider);
        OrderValidator::new(
            native_token,
            Arc::new(order_validation::banned::Users::none()),
            OrderValidPeriodConfiguration::any(),
            eip1271_skip_creation_validation,
            Default::default(),
            HooksTrampoline::Instance::new(
                Address::repeat_byte(0xcf),
                ProviderBuilder::new()
                    .connect_mocked_client(Asserter::new())
                    .erased(),
            ),
            Arc::new(order_quoter),
            Arc::new(balance_fetcher),
            Arc::new(signature_validator),
            order_simulator,
            Arc::new(limit_order_counter),
            0,
            Default::default(),
            u64::MAX,
            SameTokensPolicy::Disallow,
            no_volume_fees(),
            wrapper_validator(),
        )
    }

    /// Verifies that without the authoritative flag the signature result alone
    /// decides acceptance and the simulation result is observed only.
    #[tokio::test]
    async fn signature_and_simulation_outcome_matrix() {
        #[derive(Copy, Clone, Debug)]
        enum Sig {
            Pass,
            Invalid,
        }
        #[derive(Copy, Clone, Debug)]
        enum Sim {
            Pass,
            Reverted,
        }
        #[derive(Copy, Clone, Debug)]
        enum Expected {
            Accepted,
            InvalidSignature,
        }

        let cases: &[(Sig, Sim, Expected)] = &[
            (Sig::Pass, Sim::Pass, Expected::Accepted),
            (Sig::Pass, Sim::Reverted, Expected::Accepted),
            (Sig::Invalid, Sim::Pass, Expected::InvalidSignature),
            (Sig::Invalid, Sim::Reverted, Expected::InvalidSignature),
        ];

        for &(sig, simulation, expected) in cases {
            let label = format!("sig={sig:?} sim={simulation:?}");
            let mut signature_validator = MockSignatureValidating::new();
            signature_validator
                .expect_validate_signature_and_get_additional_gas()
                .returning(move |_| match sig {
                    Sig::Pass => Ok(0u64),
                    Sig::Invalid => Err(SignatureValidationError::Invalid),
                });
            let mut sim = MockOrderSimulating::new();
            sim.expect_simulate()
                .times(1)
                .returning(move |_, _, _| match simulation {
                    Sim::Pass => Ok(SimulationSuccess {
                        eip1271_signature_verification_gas: 0,
                    }),
                    Sim::Reverted => Err(OrderSimulationError::Reverted {
                        reason: "hook reverted".into(),
                        cause: Box::new(RevertCause::Other),
                        tenderly_url: None,
                        tenderly_request: None,
                        summary: vec![],
                    }),
                });
            let validator = build_1271_validator(
                signature_validator,
                non_authoritative_order_simulator(sim),
                false,
            );
            let result = validator
                .validate_and_construct_order(
                    make_1271_order_creation(),
                    &DomainSeparator::default(),
                    Default::default(),
                    None,
                )
                .await;
            match expected {
                Expected::Accepted => assert!(result.is_ok(), "{label}: got {result:?}"),
                Expected::InvalidSignature => assert!(
                    matches!(result, Err(ValidationError::InvalidEip1271Signature(_))),
                    "{label}: got {result:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn simulation_infra_error_does_not_reject_order() {
        let mut signature_validator = MockSignatureValidating::new();
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .returning(|_| Ok(0u64));
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate()
            .returning(|_, _, _| Err(OrderSimulationError::Infra(anyhow!("RPC down"))));
        let validator = build_1271_validator(signature_validator, order_simulator(sim), false);
        let result = validator
            .validate_and_construct_order(
                make_1271_order_creation(),
                &DomainSeparator::default(),
                Default::default(),
                None,
            )
            .await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
    }

    /// Without the authoritative flag the simulation is only observed (see
    /// `authoritative_simulation_respects_skipped_eip1271_validation` with it).
    #[tokio::test]
    async fn skip_flag_runs_simulation_only_and_never_rejects() {
        let mut signature_validator = MockSignatureValidating::new();
        // With `eip1271_skip_creation_validation = true`, the signature
        // validator must not be called.
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .times(0);
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate().returning(|_, _, _| {
            Err(OrderSimulationError::Reverted {
                reason: "x".into(),
                cause: Box::new(RevertCause::Other),
                tenderly_url: None,
                tenderly_request: None,
                summary: vec![],
            })
        });
        let validator = build_1271_validator(
            signature_validator,
            non_authoritative_order_simulator(sim),
            true,
        );
        let result = validator
            .validate_and_construct_order(
                make_1271_order_creation(),
                &DomainSeparator::default(),
                Default::default(),
                None,
            )
            .await;
        assert!(result.is_ok(), "got {result:?}");
    }

    #[tokio::test]
    async fn simulator_runs_for_non_eip1271_orders() {
        // EOA orders skip the EIP-1271 signature check but still go through
        // the simulator for observability.
        let mut signature_validator = MockSignatureValidating::new();
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .times(0);
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate().times(1).returning(|_, _, _| {
            Ok(SimulationSuccess {
                eip1271_signature_verification_gas: 0,
            })
        });
        let validator = build_1271_validator(signature_validator, order_simulator(sim), false);

        let eoa_order = OrderCreation {
            // `from = None` so `verify_owner` accepts the address recovered
            // from the non-zero ECDSA signature, letting the order reach the
            // simulator path.
            from: None,
            signature: Signature::Eip712(EcdsaSignature::non_zero()),
            ..make_1271_order_creation()
        };
        // Ignore the final result (it will fail WrongOwner/etc. later in the
        // pipeline - we only care that the sim was invoked).
        let _ = validator
            .validate_and_construct_order(
                eoa_order,
                &DomainSeparator::default(),
                Default::default(),
                None,
            )
            .await;
        // `sim.expect_simulate().times(1)` asserts on drop.
    }

    const LENDER: Address = Address::repeat_byte(0xaa);

    /// EIP-1271 order with a flashloan hint from `LENDER` that covers the
    /// sell amount, i.e. an order the simulation decides about.
    fn make_flashloan_1271_order_creation() -> OrderCreation {
        let base = make_1271_order_creation();
        OrderCreation {
            app_data: OrderCreationAppData::Full {
                full: format!(
                    r#"{{"metadata":{{"flashloan":{{"liquidityProvider":"{LENDER}","protocolAdapter":"0x2222222222222222222222222222222222222222","receiver":"0x2222222222222222222222222222222222222222","token":"{}","amount":"{}"}}}}}}"#,
                    base.sell_token, base.sell_amount
                ),
            },
            ..base
        }
    }

    fn order_simulator_ignoring_legacy_checks(sim: MockOrderSimulating) -> OrderSimulator {
        OrderSimulator {
            ignore_legacy_checks_for_lenders: HashSet::from([LENDER]),
            ..non_authoritative_order_simulator(sim)
        }
    }

    const SIGNATURE_GAS: u64 = 10;
    const SIMULATION_GAS: u64 = 20;

    fn simulation_passes() -> Result<SimulationSuccess, OrderSimulationError> {
        Ok(SimulationSuccess {
            eip1271_signature_verification_gas: SIMULATION_GAS,
        })
    }

    fn simulation_reverts() -> Result<SimulationSuccess, OrderSimulationError> {
        Err(OrderSimulationError::Reverted {
            reason: "hook reverted".into(),
            cause: Box::new(RevertCause::Other),
            tenderly_url: None,
            tenderly_request: None,
            summary: vec![],
        })
    }

    fn simulation_fails_to_run() -> Result<SimulationSuccess, OrderSimulationError> {
        Err(OrderSimulationError::Infra(anyhow!("RPC down")))
    }

    /// Validates a flashloan order from an allowlisted lender with the given
    /// legacy check and simulation outcomes. Also returns the EIP-1271 gas
    /// that reached the quote lookup.
    async fn validate_flashloan_order(
        signature: Result<u64, SignatureValidationError>,
        sufficient_allowance: bool,
        simulation: Result<SimulationSuccess, OrderSimulationError>,
    ) -> (Result<(Order, Option<Quote>), ValidationError>, Option<u64>) {
        let mut signature_validator = MockSignatureValidating::new();
        signature_validator
            .expect_validate_signature_and_get_additional_gas()
            .return_once(move |_| signature);
        let mut balance_fetcher = MockBalanceFetching::new();
        balance_fetcher
            .expect_can_transfer()
            .returning(move |_, _| match sufficient_allowance {
                true => Ok(()),
                false => Err(TransferSimulationError::InsufficientAllowance),
            });
        let quoted_gas = Arc::new(std::sync::Mutex::new(None));
        let mut order_quoter = MockOrderQuoting::new();
        order_quoter.expect_find_quote().returning({
            let quoted_gas = quoted_gas.clone();
            move |_, parameters| {
                *quoted_gas.lock().unwrap() =
                    Some(parameters.signing_scheme.additional_gas_amount());
                Ok(Default::default())
            }
        });
        let mut sim = MockOrderSimulating::new();
        sim.expect_simulate()
            .times(1)
            .return_once(move |_, _, _| simulation);
        let validator = build_1271_validator_with(
            signature_validator,
            balance_fetcher,
            order_quoter,
            order_simulator_ignoring_legacy_checks(sim),
            false,
        );

        let result = validator
            .validate_and_construct_order(
                make_flashloan_1271_order_creation(),
                &DomainSeparator::default(),
                Default::default(),
                None,
            )
            .await;
        let quoted_gas = *quoted_gas.lock().unwrap();
        (result, quoted_gas)
    }

    #[tokio::test]
    async fn flashloan_order_passing_all_checks_uses_simulation_gas() {
        let (result, gas) =
            validate_flashloan_order(Ok(SIGNATURE_GAS), true, simulation_passes()).await;
        assert!(result.is_ok(), "got {result:?}");
        assert_eq!(gas, Some(SIMULATION_GAS));
    }

    #[tokio::test]
    async fn flashloan_order_with_invalid_signature_accepted_by_passing_simulation() {
        let (result, gas) = validate_flashloan_order(
            Err(SignatureValidationError::Invalid),
            true,
            simulation_passes(),
        )
        .await;
        assert!(result.is_ok(), "got {result:?}");
        assert_eq!(gas, Some(SIMULATION_GAS));
    }

    #[tokio::test]
    async fn flashloan_order_with_insufficient_allowance_accepted_by_passing_simulation() {
        let (result, gas) =
            validate_flashloan_order(Ok(SIGNATURE_GAS), false, simulation_passes()).await;
        assert!(result.is_ok(), "got {result:?}");
        assert_eq!(gas, Some(SIMULATION_GAS));
    }

    #[tokio::test]
    async fn flashloan_order_passing_legacy_checks_rejected_when_simulation_reverts() {
        let (result, _) =
            validate_flashloan_order(Ok(SIGNATURE_GAS), true, simulation_reverts()).await;
        assert!(
            matches!(result, Err(ValidationError::OrderSimulationFailed { .. })),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn flashloan_order_with_invalid_signature_rejected_when_simulation_reverts() {
        let (result, _) = validate_flashloan_order(
            Err(SignatureValidationError::Invalid),
            true,
            simulation_reverts(),
        )
        .await;
        assert!(
            matches!(result, Err(ValidationError::OrderSimulationFailed { .. })),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn flashloan_order_passing_legacy_checks_accepted_when_simulation_fails_to_run() {
        let (result, gas) =
            validate_flashloan_order(Ok(SIGNATURE_GAS), true, simulation_fails_to_run()).await;
        assert!(result.is_ok(), "got {result:?}");
        assert_eq!(gas, Some(SIGNATURE_GAS));
    }

    #[tokio::test]
    async fn flashloan_order_with_invalid_signature_rejected_when_simulation_fails_to_run() {
        let (result, _) = validate_flashloan_order(
            Err(SignatureValidationError::Invalid),
            true,
            simulation_fails_to_run(),
        )
        .await;
        assert!(
            matches!(result, Err(ValidationError::InvalidEip1271Signature(_))),
            "got {result:?}"
        );
    }

    /// The simulation only overrules the legacy checks for orders that carry
    /// a flashloan hint from an allowlisted lender.
    #[tokio::test]
    async fn simulation_does_not_overrule_legacy_checks_without_allowlisted_lender() {
        let cases = [
            (make_flashloan_1271_order_creation(), HashSet::new()),
            (make_1271_order_creation(), HashSet::from([LENDER])),
        ];
        for (order, ignore_legacy_checks_for_lenders) in cases {
            let mut signature_validator = MockSignatureValidating::new();
            signature_validator
                .expect_validate_signature_and_get_additional_gas()
                .returning(|_| Err(SignatureValidationError::Invalid));
            let mut sim = MockOrderSimulating::new();
            sim.expect_simulate().times(1).returning(|_, _, _| {
                Ok(SimulationSuccess {
                    eip1271_signature_verification_gas: 0,
                })
            });
            let simulator = OrderSimulator {
                ignore_legacy_checks_for_lenders,
                ..non_authoritative_order_simulator(sim)
            };
            let validator = build_1271_validator(signature_validator, simulator, false);

            let result = validator
                .validate_and_construct_order(
                    order,
                    &DomainSeparator::default(),
                    Default::default(),
                    None,
                )
                .await;

            assert!(
                matches!(result, Err(ValidationError::InvalidEip1271Signature(_))),
                "got {result:?}"
            );
        }
    }
}
