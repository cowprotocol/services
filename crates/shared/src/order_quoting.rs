use {
    crate::{
        db_order_conversions::order_kind_from,
        fee::FeeParameters,
        order_validation::PreOrderData,
    },
    alloy::primitives::{Address, U256, U512, ruint::UintTryFrom},
    anyhow::{Context, Result},
    chrono::{DateTime, Duration, Utc},
    database::quotes::{Quote as QuoteRow, QuoteKind},
    futures::{StreamExt, TryFutureExt},
    gas_price_estimation::GasPriceEstimating,
    model::{
        interaction::InteractionData,
        order::OrderKind,
        quote::{
            OrderQuoteRequest,
            OrderQuoteSide,
            PriceQuality,
            QuoteId,
            QuoteSigningScheme,
            SellAmount,
        },
    },
    num::FromPrimitive,
    number::conversions::big_decimal_to_u256,
    price_estimation::{
        self,
        CompetitionPriceEstimating,
        Estimate,
        PriceEstimationError,
        RankedEstimates,
        StreamingPriceEstimating,
        Verification,
        native::NativePriceEstimating,
        trade_finding::external::dto,
    },
    std::sync::Arc,
    thiserror::Error,
    tracing::instrument,
};

/// Order parameters for quoting.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QuoteParameters {
    pub sell_token: Address,
    pub buy_token: Address,
    pub side: OrderQuoteSide,
    pub verification: Verification,
    pub signing_scheme: QuoteSigningScheme,
    pub hook_gas: u64,
    /// Whether this quote is intended for fast-path (out-of-competition)
    /// execution.
    pub fast_path: bool,
    /// The price quality the quote was requested with. Does not select the
    /// estimators (the quoter serving the request does); it is passed on to
    /// the solvers so they know whether their quote will be verified.
    pub price_quality: PriceQuality,
    pub timeout: Option<std::time::Duration>,
}

impl QuoteParameters {
    fn to_price_query(
        &self,
        default_quote_timeout: std::time::Duration,
        max_quote_timeout: std::time::Duration,
    ) -> price_estimation::Query {
        let (kind, in_amount) = self.side.kind_and_amount();

        let timeout = self
            .timeout
            .unwrap_or(default_quote_timeout)
            .min(max_quote_timeout);

        price_estimation::Query {
            verification: self.verification.clone(),
            sell_token: self.sell_token,
            buy_token: self.buy_token,
            in_amount,
            kind,
            block_dependent: true,
            fast_path: self.fast_path,
            price_quality: self.price_quality,
            timeout,
        }
    }
}

impl AdditionalCost for QuoteParameters {
    fn signing_scheme(&self) -> &QuoteSigningScheme {
        &self.signing_scheme
    }

    fn hook_gas(&self) -> u64 {
        self.hook_gas
    }
}

/// Gas the settlement will consume on top of the quote's `gas_amount`.
pub trait AdditionalCost {
    fn signing_scheme(&self) -> &QuoteSigningScheme;

    /// The hook gas limits declared in the app data.
    fn hook_gas(&self) -> u64;

    /// Returns the gas the settlement will consume on top of the quote's
    /// `gas_amount`: ERC-1271 signature verification and, for unverified
    /// quotes, the order's hooks.
    ///
    /// The verifying simulation executes the order's hooks, so for verified
    /// quotes their cost is already part of the measured `gas_amount` and
    /// budgeting the declared hook gas limits again would double count them.
    /// The simulation fakes the trader's signature with pre-sign however, so
    /// ERC-1271 verification gas is never simulated and always needs to be
    /// added.
    fn additional_cost(&self, verified: bool) -> u64 {
        let hook_gas = if verified { 0 } else { self.hook_gas() };
        self.signing_scheme()
            .additional_gas_amount()
            .saturating_add(hook_gas)
    }
}

/// A calculated order quote.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quote {
    pub id: Option<QuoteId>,
    pub data: QuoteData,
    /// The final computed sell amount for the quote.
    ///
    /// Note that this is different than the `QuoteData::quoted_sell_amount` for
    /// quotes computed with `SellAmount::BeforeFee` (specifically, it will be
    /// `quoted_sell_amount - fee_amount` in those cases).
    pub sell_amount: U256,
    /// The final computed buy amount for the quote.
    ///
    /// Note that this is different than the `QuoteData::quoted_buy_amount` for
    /// quotes computed with `SellAmount::BeforeFee` (specifically, it will be
    /// scaled down to account for the computed `fee_amount`).
    pub buy_amount: U256,
    /// The fee amount for any order created for this quote. The fee is
    /// denoted in the sell token.
    pub fee_amount: U256,
}

impl Quote {
    /// Creates a new `Quote`.
    pub fn new(id: Option<QuoteId>, data: QuoteData) -> Self {
        Self {
            id,
            sell_amount: data.quoted_sell_amount,
            buy_amount: data.quoted_buy_amount,
            fee_amount: data.fee_parameters.fee(),
            data,
        }
    }

    /// Adjusts the quote fee to include arbitrary additional costs.
    pub fn with_additional_cost(mut self, additional_cost: u64) -> Self {
        // Be careful not to modify `self.data` as this represents the actual
        // quote data that is stored in the database. Instead, update the
        // computed fee fields.
        self.fee_amount = self
            .data
            .fee_parameters
            .fee_with_additional_cost(additional_cost);

        self
    }

    /// Scales order buy amount to the specified sell amount.
    ///
    /// This allows scaling the quoted amounts to some lower sell amount
    /// accounting for fees (for quotes with sell amounts **before** fees for
    /// example).
    ///
    /// Since this method is indented for **scaling down** buy and sell amounts,
    /// it assumes that the final buy amount will never overflow a `U256` and
    /// _will saturate_ to `U256::MAX` if this is used to scale up past the
    /// maximum value.
    pub fn with_scaled_sell_amount(mut self, sell_amount: U256) -> Self {
        self.sell_amount = sell_amount;
        // Use `full_mul: (U256, U256) -> U512` to avoid any overflow
        // errors computing the initial product.

        self.buy_amount = U256::uint_try_from(
            self.data
                .quoted_buy_amount
                .widening_mul::<_, _, 512, 8>(sell_amount)
                / U512::from(self.data.quoted_sell_amount),
        )
        .unwrap_or(U256::MAX);

        self
    }

    /// Converts this Quote to model OrderQuote.
    pub fn try_to_model_order_quote(&self) -> Result<model::order::OrderQuote> {
        Ok(model::order::OrderQuote {
            gas_amount: bigdecimal::BigDecimal::from_f64(self.data.fee_parameters.gas_amount)
                .context("gas amount is not a valid BigDecimal")?,
            gas_price: bigdecimal::BigDecimal::from_f64(self.data.fee_parameters.gas_price)
                .context("gas price is not a valid BigDecimal")?,
            sell_token_price: bigdecimal::BigDecimal::from_f64(
                self.data.fee_parameters.sell_token_price,
            )
            .context("sell token price is not a valid BigDecimal")?,
            sell_amount: self.sell_amount,
            buy_amount: self.buy_amount,
            fee_amount: self.fee_amount,
            solver: self.data.solver,
            verified: self.data.verified,
            metadata: serde_json::to_value(&self.data.metadata)?,
        })
    }
}

/// Detailed data for the final computed quote.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuoteData {
    pub sell_token: Address,
    pub buy_token: Address,
    /// The sell amount used when computing the exchange rate for this quote.
    ///
    /// For buy orders, this will be the expected sell amount for some fixed
    /// buy amount. For sell order of the `SellAmount::BeforeFee` variant, this
    /// will be the total `sell_amount + fee_amount`. For sell orders of the
    /// `SellAmount::AfterFee` variant, this will be the fixed sell amount of
    /// the order used for price estimates.
    pub quoted_sell_amount: U256,
    /// The buy amount used when computing the exchange rate for this quote.
    ///
    /// For buy orders, this will be the fixed buy amount. For sell order of the
    /// `SellAmount::BeforeFee` variant, this will be the expected buy amount if
    /// `sell_amount + fee_amount` were traded. For sell orders of the
    /// `SellAmount::AfterFee` variant, this will be the expected sell amount if
    /// exactly `sell_amount` were traded.
    pub quoted_buy_amount: U256,
    pub fee_parameters: FeeParameters,
    /// The native price of the buy token, like
    /// `FeeParameters::sell_token_price` for the sell token. `None` for a
    /// quote stored before the database kept it.
    pub buy_token_price: Option<f64>,
    /// The native price of the USD reference token. `None` when the quoter
    /// had no price for it or the quote was stored before the database kept it.
    pub usd_token_price: Option<f64>,
    pub kind: OrderKind,
    pub expiration: DateTime<Utc>,
    /// Since different quote kinds have different expirations,
    /// we need to store the quote kind to prevent missuse of quotes.
    pub quote_kind: QuoteKind,
    /// The address of the solver that provided the quote.
    pub solver: Address,
    /// Were we able to verify that this quote is accurate?
    pub verified: bool,
    /// Additional data associated with the quote.
    pub metadata: QuoteMetadata,
}

/// Collection of data that describes the full quote comptition (request,
/// all quotes, native prices, gas price). Guaranteed to contain at least
/// one quote by construction.
#[derive(Clone, PartialEq)]
pub struct QuoteCompetition {
    pub request: QuoteRequest,
    /// All quotes sorted from best to worst. Guaranteed to be non-empty.
    quotes: Vec<QuoteResponse>,
    pub metadata: QuoteCompetitionMetadata,
}

// Custom [`Debug`] implementation to not log the entire quote competition.
// Only the winning quote is relevant for logging.
impl std::fmt::Debug for QuoteCompetition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let winner = self.quotes.first().expect("non-empty by construction");
        f.debug_struct("QuoteCompetition")
            .field("request", &self.request)
            .field("metadata", &self.metadata)
            .field("quotes", &self.quotes.len())
            .field("winner_solver", &winner.solver)
            .field("winner_quote_id", &winner.quote_id)
            .field("winner_sell_amount", &winner.quoted_sell_amount)
            .field("winner_buy_amount", &winner.quoted_buy_amount)
            .field("winner_gas_amount", &winner.gas_amount)
            .field("winner_verified", &winner.verified)
            .field("winner_supports_fast_path", &winner.supports_fast_path)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuoteRequest {
    pub sell_token: Address,
    pub buy_token: Address,
    pub input_amount: U256,
    pub quote_kind: QuoteKind,
    pub kind: OrderKind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuoteCompetitionMetadata {
    /// Id of the quote: the id the winning solver was asked with. The stored
    /// quote gets this id, and the order placed with the quote references it.
    pub quote_id: QuoteId,
    /// Whether the quote was requested for fast-path execution, in which case
    /// the competition is staged for the autopilot to settle it directly.
    pub fast_path: bool,
    pub expiration: DateTime<Utc>,
    pub gas_price: f64,
    pub buy_token_price: f64,
    pub sell_token_price: f64,
    /// The native price of the USD reference token. `None` when the quoter
    /// had no price for it.
    pub usd_token_price: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuoteResponse {
    pub solver: Address,
    pub quoted_sell_amount: U256,
    pub quoted_buy_amount: U256,
    pub gas_amount: f64,
    pub verified: bool,
    pub supports_fast_path: bool,
    /// Id the solver was asked with, under which its driver caches a
    /// fast-path solution. `None` for quotes no solver produced.
    pub quote_id: Option<QuoteId>,
    pub metadata: QuoteMetadata,
}

impl QuoteCompetition {
    /// Constructor enforcing that there is at least 1 quote.
    pub(crate) fn new(
        request: QuoteRequest,
        best: QuoteResponse,
        rest: impl IntoIterator<Item = QuoteResponse>,
        metadata: QuoteCompetitionMetadata,
    ) -> Self {
        let quotes = std::iter::once(best).chain(rest).collect();
        Self {
            request,
            quotes,
            metadata,
        }
    }

    /// All quotes sorted from best to worst. Guaranteed to be non-empty.
    pub fn quotes(&self) -> &[QuoteResponse] {
        &self.quotes
    }

    /// Flattens the winning quote and metadata from the competition in
    /// a `QuoteData`.
    pub fn to_quote_data(&self) -> QuoteData {
        let winner = self.quotes.first().expect("non-empty by construction");
        QuoteData {
            sell_token: self.request.sell_token,
            buy_token: self.request.buy_token,
            quoted_sell_amount: winner.quoted_sell_amount,
            quoted_buy_amount: winner.quoted_buy_amount,
            fee_parameters: FeeParameters {
                gas_amount: winner.gas_amount,
                gas_price: self.metadata.gas_price,
                sell_token_price: self.metadata.sell_token_price,
            },
            buy_token_price: Some(self.metadata.buy_token_price),
            usd_token_price: self.metadata.usd_token_price,
            kind: self.request.kind,
            expiration: self.metadata.expiration,
            quote_kind: self.request.quote_kind.clone(),
            solver: winner.solver,
            verified: winner.verified,
            metadata: winner.metadata.clone(),
        }
    }

    /// Produces the final `Quote` for this competition. Applies
    /// additional-cost adjustments, and scales sell/buy amounts when the
    /// caller asked for a `SellAmount::BeforeFee` sell order.
    pub fn to_final_quote(&self, parameters: &QuoteParameters) -> Quote {
        let data = self.to_quote_data();
        let additional_cost = parameters.additional_cost(data.verified);
        let mut quote = Quote::new(None, data).with_additional_cost(additional_cost);

        if let OrderQuoteSide::Sell {
            sell_amount:
                SellAmount::BeforeFee {
                    value: sell_amount_before_fee,
                },
        } = &parameters.side
        {
            let sell_amount = sell_amount_before_fee
                .get()
                .saturating_sub(quote.fee_amount);
            quote = quote.with_scaled_sell_amount(sell_amount);
        }

        quote
    }
}

impl TryFrom<QuoteRow> for QuoteData {
    type Error = anyhow::Error;

    fn try_from(row: QuoteRow) -> Result<QuoteData> {
        Ok(QuoteData {
            sell_token: Address::from_slice(&row.sell_token.0),
            buy_token: Address::from_slice(&row.buy_token.0),
            quoted_sell_amount: big_decimal_to_u256(&row.sell_amount)
                .context("quoted sell amount is not a valid U256")?,
            quoted_buy_amount: big_decimal_to_u256(&row.buy_amount)
                .context("quoted buy amount is not a valid U256")?,
            fee_parameters: FeeParameters {
                gas_amount: row.gas_amount,
                gas_price: row.gas_price,
                sell_token_price: row.sell_token_price,
            },
            buy_token_price: row.buy_token_price,
            usd_token_price: row.usd_token_price,
            kind: order_kind_from(row.order_kind),
            expiration: row.expiration_timestamp,
            quote_kind: row.quote_kind,
            solver: Address::from_slice(&row.solver.0),
            verified: row.verified,
            metadata: row.metadata.try_into()?,
        })
    }
}

#[cfg_attr(any(test, feature = "test-util"), mockall::automock)]
#[async_trait::async_trait]
pub trait OrderQuoting: Send + Sync {
    /// Computes a quote for the specified order parameters. Doesn't store the
    /// quote.
    async fn calculate_quote(
        &self,
        parameters: QuoteParameters,
    ) -> Result<QuoteCompetition, CalculateQuoteError>;

    /// Stores a quote.
    async fn store_quote(&self, competition: QuoteCompetition) -> Result<QuoteId>;

    /// Finds an existing quote.
    async fn find_quote(
        &self,
        id: Option<QuoteId>,
        parameters: QuoteSearchParameters,
    ) -> Result<Quote, FindQuoteError>;
}

#[derive(Error, Debug)]
pub enum CalculateQuoteError {
    #[error("sell amount does not cover fee {fee_amount:?}")]
    SellAmountDoesNotCoverFee { fee_amount: U256 },

    #[error("{estimator_kind:?} estimator failed: {source}")]
    Price {
        estimator_kind: EstimatorKind,
        source: PriceEstimationError,
    },

    #[error("failed to verify quote")]
    QuoteNotVerified,

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<(EstimatorKind, PriceEstimationError)> for CalculateQuoteError {
    fn from((estimator_kind, source): (EstimatorKind, PriceEstimationError)) -> Self {
        Self::Price {
            estimator_kind,
            source,
        }
    }
}

#[derive(Debug)]
pub enum EstimatorKind {
    /// The gas price estimator.
    Gas,
    /// Estimator for calculating the token pair price of an order.
    Regular,
    /// Estimator for calculating the native token price of order's sell token.
    NativeSell,
    /// Estimator for calculating the native token price of order's buy token.
    NativeBuy,
}

#[derive(Error, Debug)]
pub enum FindQuoteError {
    #[error("quote not found")]
    NotFound(Option<QuoteId>),

    #[error("quote does not match parameters")]
    ParameterMismatch(Box<QuoteData>),

    #[error("quote expired")]
    Expired(DateTime<Utc>),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Fields for searching stored quotes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QuoteSearchParameters {
    pub sell_token: Address,
    pub buy_token: Address,
    pub sell_amount: U256,
    pub buy_amount: U256,
    pub fee_amount: U256,
    pub kind: OrderKind,
    pub signing_scheme: QuoteSigningScheme,
    /// Sum of the gas limits of the order's pre- and post-hooks.
    pub hook_gas: u64,
    pub verification: Verification,
    pub fast_path: bool,
}

impl QuoteSearchParameters {
    /// Returns true if the search parameter instance matches the specified
    /// quote data.
    fn matches(&self, data: &QuoteData) -> bool {
        let amounts_match = match self.kind {
            OrderKind::Buy => self.buy_amount == data.quoted_buy_amount,
            OrderKind::Sell => {
                self.sell_amount == data.quoted_sell_amount
                    || self.sell_amount + self.fee_amount == data.quoted_sell_amount
            }
        };

        amounts_match
            && (self.sell_token, self.buy_token, self.kind)
                == (data.sell_token, data.buy_token, data.kind)
    }
}

impl AdditionalCost for QuoteSearchParameters {
    fn signing_scheme(&self) -> &QuoteSigningScheme {
        &self.signing_scheme
    }

    fn hook_gas(&self) -> u64 {
        self.hook_gas
    }
}

#[cfg_attr(test, mockall::automock)]
#[async_trait::async_trait]
pub trait QuoteStoring: Send + Sync {
    /// Saves a quote and returns its ID.
    ///
    /// This storage implementation should return `None` to indicate that it
    /// will not store the quote.
    async fn save(&self, data: QuoteCompetition) -> Result<QuoteId>;

    /// Retrieves an existing quote by ID.
    async fn get(&self, id: QuoteId) -> Result<Option<QuoteData>>;

    /// Retrieves an existing quote by ID.
    async fn find(
        &self,
        parameters: QuoteSearchParameters,
        expiration: DateTime<Utc>,
    ) -> Result<Option<(QuoteId, QuoteData)>>;

    /// Allocates an id for a quote no solver was asked for (e.g. trivial
    /// ETH/WETH quotes). Quotes computed by solvers carry the id their solver
    /// was asked with instead.
    async fn next_quote_id(&self) -> Result<QuoteId>;
}

#[cfg_attr(test, mockall::automock)]
pub trait Now: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

impl<F> Now for F
where
    F: Fn() -> DateTime<Utc> + Send + Sync,
{
    fn now(&self) -> DateTime<Utc> {
        (self)()
    }
}

impl Now for DateTime<Utc> {
    fn now(&self) -> DateTime<Utc> {
        *self
    }
}

pub struct Validity {
    pub eip1271_onchain_quote: Duration,
    pub presign_onchain_quote: Duration,
    pub standard_quote: Duration,
    /// Shorter deadline for fast-path quotes to limit the free option granted
    /// to users between quoting and settlement.
    pub fast_path_quote: Duration,
}

#[cfg(test)]
impl Default for Validity {
    fn default() -> Self {
        Self {
            eip1271_onchain_quote: Duration::seconds(600),
            presign_onchain_quote: Duration::seconds(600),
            standard_quote: Duration::seconds(60),
            fast_path_quote: Duration::seconds(10),
        }
    }
}

/// An order quoter implementation that relies
pub struct OrderQuoter {
    price_estimator: Arc<dyn CompetitionPriceEstimating>,
    native_price_estimator: Arc<dyn NativePriceEstimating>,
    gas_estimator: Arc<dyn GasPriceEstimating>,
    storage: Arc<dyn QuoteStoring>,
    now: Arc<dyn Now>,
    validity: Validity,
    default_quote_timeout: std::time::Duration,
    max_quote_timeout: std::time::Duration,
    streaming_price_estimator: Option<Arc<dyn StreamingPriceEstimating>>,
    /// The token whose native price each quote keeps as the price of USD,
    /// e.g. USDC.
    usd_reference_token: Address,
}

impl OrderQuoter {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        price_estimator: Arc<dyn CompetitionPriceEstimating>,
        native_price_estimator: Arc<dyn NativePriceEstimating>,
        gas_estimator: Arc<dyn GasPriceEstimating>,
        storage: Arc<dyn QuoteStoring>,
        validity: Validity,
        default_quote_timeout: std::time::Duration,
        max_quote_timeout: std::time::Duration,
        usd_reference_token: Address,
    ) -> Self {
        assert!(
            max_quote_timeout >= default_quote_timeout,
            "max-quote-timeout needs to be greater or equal quote-timeout"
        );
        Self {
            price_estimator,
            native_price_estimator,
            gas_estimator,
            storage,
            now: Arc::new(Utc::now),
            validity,
            default_quote_timeout,
            max_quote_timeout,
            streaming_price_estimator: None,
            usd_reference_token,
        }
    }

    /// The native price of the USD reference token. A quote does not fail
    /// without it: `None` when the estimate fails.
    async fn usd_token_price(&self, timeout: std::time::Duration) -> Option<f64> {
        let token = self.usd_reference_token;
        self.native_price_estimator
            .estimate_native_price(token, timeout)
            .await
            .inspect_err(
                |err| tracing::warn!(?err, %token, "no native price for the USD reference token"),
            )
            .ok()
    }

    pub fn with_streaming_estimator(
        mut self,
        estimator: Arc<dyn StreamingPriceEstimating>,
    ) -> Self {
        self.streaming_price_estimator = Some(estimator);
        self
    }

    /// The id the winning estimate's quote is stored under: the id its solver
    /// was asked with, or a freshly allocated one for quotes no solver was
    /// asked for (e.g. trivial ETH/WETH quotes).
    async fn quote_id_for(
        &self,
        best: &price_estimation::Estimate,
    ) -> Result<QuoteId, CalculateQuoteError> {
        match best.quote_id {
            Some(id) => Ok(id),
            None => Ok(self.storage.next_quote_id().await?),
        }
    }

    /// Computes the absolute expiration timestamp for a new quote
    /// depending on the quote's parameters (fast path, signing scheme).
    fn quote_expiration(&self, parameters: &QuoteParameters) -> DateTime<Utc> {
        let validity = if parameters.fast_path {
            self.validity.fast_path_quote
        } else {
            match parameters.signing_scheme {
                QuoteSigningScheme::Eip1271 {
                    onchain_order: true,
                    ..
                } => self.validity.eip1271_onchain_quote,
                QuoteSigningScheme::PreSign {
                    onchain_order: true,
                } => self.validity.presign_onchain_quote,
                _ => self.validity.standard_quote,
            }
        };
        self.now.now() + validity
    }

    async fn compute_quote_data(
        &self,
        parameters: &QuoteParameters,
    ) -> Result<QuoteCompetition, CalculateQuoteError> {
        let expiration = self.quote_expiration(parameters);

        let trade_query =
            Arc::new(parameters.to_price_query(self.default_quote_timeout, self.max_quote_timeout));
        let (
            effective_gas_price,
            trade_estimates,
            sell_token_price,
            buy_token_price,
            usd_token_price,
        ) = futures::try_join!(
            self.gas_estimator
                .effective_gas_price()
                .map_err(|err| CalculateQuoteError::from((
                    EstimatorKind::Gas,
                    PriceEstimationError::ProtocolInternal(err)
                ))),
            self.price_estimator
                .estimates(trade_query.clone())
                .map_err(|err| CalculateQuoteError::from((EstimatorKind::Regular, err))),
            self.native_price_estimator
                .estimate_native_price(parameters.sell_token, trade_query.timeout)
                .map_err(|err| (EstimatorKind::NativeSell, err).into()),
            self.native_price_estimator
                .estimate_native_price(parameters.buy_token, trade_query.timeout)
                .map_err(|err| (EstimatorKind::NativeBuy, err).into()),
            async { Ok(self.usd_token_price(trade_query.timeout).await) },
        )?;

        let quote_id = self.quote_id_for(trade_estimates.best()).await?;
        assemble_quote_data(
            parameters,
            trade_estimates,
            effective_gas_price,
            sell_token_price,
            buy_token_price,
            usd_token_price,
            expiration,
            quote_id,
        )
    }
}

#[async_trait::async_trait]
impl OrderQuoting for OrderQuoter {
    #[instrument(skip_all)]
    async fn calculate_quote(
        &self,
        parameters: QuoteParameters,
    ) -> Result<QuoteCompetition, CalculateQuoteError> {
        let competition = self.compute_quote_data(&parameters).await?;
        tracing::debug!(?competition, "computed quote");
        Ok(competition)
    }

    #[instrument(skip_all)]
    async fn store_quote(&self, competition: QuoteCompetition) -> Result<QuoteId> {
        self.storage.save(competition).await
    }

    #[instrument(skip_all)]
    async fn find_quote(
        &self,
        id: Option<QuoteId>,
        parameters: QuoteSearchParameters,
    ) -> Result<Quote, FindQuoteError> {
        let scaled_sell_amount = match parameters.kind {
            OrderKind::Sell => Some(parameters.sell_amount),
            OrderKind::Buy => None,
        };

        let now = self.now.now();
        let additional_cost = |verified| parameters.additional_cost(verified);
        let (additional_cost_verified, additional_cost_unverified) =
            (additional_cost(true), additional_cost(false));
        let quote = async {
            let (id, data) = match id {
                Some(id) => {
                    let data = self
                        .storage
                        .get(id)
                        .await?
                        .ok_or(FindQuoteError::NotFound(Some(id)))?;

                    if !parameters.matches(&data) {
                        return Err(FindQuoteError::ParameterMismatch(Box::new(data)));
                    }
                    if data.expiration < now {
                        return Err(FindQuoteError::Expired(data.expiration));
                    }

                    (id, data)
                }
                None => self
                    .storage
                    .find(parameters, now)
                    .await?
                    .ok_or(FindQuoteError::NotFound(None))?,
            };
            Ok(Quote::new(Some(id), data))
        }
        .await?;
        let additional_cost = if quote.data.verified {
            additional_cost_verified
        } else {
            additional_cost_unverified
        };
        let quote = quote.with_additional_cost(additional_cost);

        let quote = match scaled_sell_amount {
            Some(sell_amount) => quote.with_scaled_sell_amount(sell_amount),
            None => quote,
        };

        tracing::debug!(?quote, "found quote");
        Ok(quote)
    }
}

#[async_trait::async_trait]
pub trait StreamingQuoting: Send + Sync {
    /// Fetches gas and native prices once, then yields one `Quote` per solver
    /// result as it arrives. Each yielded quote is persisted (as opposed to
    /// just the final quote in the one-shot quote endpoint) so it can be
    /// referenced by id during a later order placement.
    async fn calculate_quote_stream(
        &self,
        parameters: QuoteParameters,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<Quote, CalculateQuoteError>>,
        CalculateQuoteError,
    >;
}

#[async_trait::async_trait]
impl StreamingQuoting for OrderQuoter {
    async fn calculate_quote_stream(
        &self,
        parameters: QuoteParameters,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<Quote, CalculateQuoteError>>,
        CalculateQuoteError,
    > {
        let estimator = self.streaming_price_estimator.clone().ok_or_else(|| {
            CalculateQuoteError::Other(anyhow::anyhow!("streaming estimator not configured"))
        })?;

        let trade_query =
            Arc::new(parameters.to_price_query(self.default_quote_timeout, self.max_quote_timeout));

        let (effective_gas_price, sell_token_price, buy_token_price, usd_token_price) = futures::try_join!(
            self.gas_estimator
                .effective_gas_price()
                .map_err(|err| CalculateQuoteError::from((
                    EstimatorKind::Gas,
                    PriceEstimationError::ProtocolInternal(err)
                ))),
            self.native_price_estimator
                .estimate_native_price(parameters.sell_token, trade_query.timeout)
                .map_err(|err| CalculateQuoteError::from((EstimatorKind::NativeSell, err))),
            // We don't care about the native price of the buy_token for the
            // quote but we need it when we build the auction. To prevent
            // creating orders which we can't settle later on we make the native
            // buy_token price a requirement here as well.
            self.native_price_estimator
                .estimate_native_price(parameters.buy_token, trade_query.timeout)
                .map_err(|err| CalculateQuoteError::from((EstimatorKind::NativeBuy, err))),
            async { Ok(self.usd_token_price(trade_query.timeout).await) },
        )?;

        let expiration = self.quote_expiration(&parameters);

        let storage = self.storage.clone();

        let stream = async_stream::stream! {
            let inner = estimator.estimate_stream(trade_query);
            futures::pin_mut!(inner);

            // Errors are only surfaced at the end if no quote ever succeeds.
            let mut deferred_err: Option<CalculateQuoteError> = None;
            let mut any_ok = false;
            // All usable quotes seen so far, in arrival order. The inner
            // stream guarantees each new item ranks strictly better than
            // the previous best, so the *last* item is always the current
            // winner. When we build `RankedEstimates` we iterate in
            // reverse so the best sits at index 0.
            let mut quotes: Vec<price_estimation::Estimate> = Vec::new();
            while let Some(result) = inner.next().await {
                let new_best_quote = match result {
                    Ok(e) => e,
                    // An inner error is terminal but less specific than SellAmountDoesNotCoverFee, so it should not mask the latter.
                    Err(err) => {
                        deferred_err = deferred_err.or(Some(CalculateQuoteError::from((EstimatorKind::Regular, err))));
                        continue;
                    }
                };
                // Drop estimates with zero gas or zero output to avoid emitting garbage quotes.
                if new_best_quote.gas == 0 || new_best_quote.out_amount.is_zero() {
                    continue;
                }
                quotes.push(new_best_quote.clone());
                let quote_id = match new_best_quote.quote_id {
                    Some(id) => id,
                    None => match storage.next_quote_id().await {
                        Ok(id) => id,
                        Err(err) => {
                            tracing::error!(?err, "failed to allocate quote id");
                            continue;
                        }
                    },
                };
                let competition = match assemble_quote_data(
                    &parameters,
                    // skip 1 item in reverse iter to not clone best quote twice
                    RankedEstimates::new(new_best_quote, quotes.iter().rev().skip(1).cloned()),
                    effective_gas_price,
                    sell_token_price,
                    buy_token_price,
                    usd_token_price,
                    expiration,
                    quote_id,
                ) {
                    Ok(c) => c,
                    Err(err @ CalculateQuoteError::SellAmountDoesNotCoverFee { .. }) => {
                        // A more actionable error than a generic inner one.
                        deferred_err = Some(err);
                        continue;
                    }
                    Err(err) => {
                        deferred_err = deferred_err.or(Some(err));
                        continue;
                    }
                };
                let mut quote = competition.to_final_quote(&parameters);
                // Store latest state of the quote competition. (later iterations of
                // the loop will update the DB state)
                match storage.save(competition).await {
                    Ok(id) => quote.id = Some(id),
                    Err(err) => tracing::error!(?err, "failed to persist streamed quote"),
                }
                any_ok = true;
                yield Ok(quote);
            }
            // No quote succeeded: surface the deferred fee error, if any.
            if !any_ok && let Some(err) = deferred_err {
                yield Err(err);
            }
        };

        Ok(stream.boxed())
    }
}

impl From<&OrderQuoteRequest> for PreOrderData {
    fn from(quote_request: &OrderQuoteRequest) -> Self {
        let owner = quote_request.from;
        Self {
            owner,
            sell_token: quote_request.sell_token,
            buy_token: quote_request.buy_token,
            receiver: quote_request.receiver,
            valid_to: quote_request.validity.actual_valid_to(),
            partially_fillable: false,
            buy_token_balance: quote_request.buy_token_balance,
            sell_token_balance: quote_request.sell_token_balance,
            signing_scheme: quote_request.signing_scheme.into(),
            kind: match quote_request.side {
                OrderQuoteSide::Buy { .. } => OrderKind::Buy,
                OrderQuoteSide::Sell { .. } => OrderKind::Sell,
            },
        }
    }
}

pub fn quote_kind_from_signing_scheme(scheme: &QuoteSigningScheme) -> QuoteKind {
    match scheme {
        QuoteSigningScheme::Eip1271 {
            onchain_order: true,
            ..
        } => QuoteKind::Eip1271OnchainOrder,
        QuoteSigningScheme::PreSign {
            onchain_order: true,
        } => QuoteKind::PreSignOnchainOrder,
        _ => QuoteKind::Standard,
    }
}

/// Assembles a `QuoteCompetition` from every ranked estimate plus the
/// competition-level context (native prices, gas price, expiration). Fails
/// with [`CalculateQuoteError::SellAmountDoesNotCoverFee`] when the winner's
/// fee would consume the entire requested `SellAmount::BeforeFee` amount, so
/// the returned competition is guaranteed to produce a usable `Quote` via
/// `QuoteCompetition::to_final_quote`.
#[expect(clippy::too_many_arguments)]
fn assemble_quote_data(
    parameters: &QuoteParameters,
    estimates: RankedEstimates,
    effective_gas_price: u128,
    sell_token_price: f64,
    buy_token_price: f64,
    usd_token_price: Option<f64>,
    expiration: DateTime<Utc>,
    quote_id: QuoteId,
) -> Result<QuoteCompetition, CalculateQuoteError> {
    let kind = match &parameters.side {
        OrderQuoteSide::Sell { .. } => OrderKind::Sell,
        OrderQuoteSide::Buy { .. } => OrderKind::Buy,
    };
    // For sell orders the request amount is fixed on the sell side; for buy
    // orders it's fixed on the buy side. In either case that value is what we
    // record on the `QuoteRequest` while the per-quote amounts live on each
    // `QuoteResponse`.
    let input_amount = match &parameters.side {
        OrderQuoteSide::Sell {
            sell_amount: SellAmount::BeforeFee { value: sell_amount },
        }
        | OrderQuoteSide::Sell {
            sell_amount: SellAmount::AfterFee { value: sell_amount },
        } => sell_amount.get(),
        OrderQuoteSide::Buy {
            buy_amount_after_fee: buy_amount,
        } => buy_amount.get(),
    };

    let into_quote_response = |estimate: Estimate| -> QuoteResponse {
        let (quoted_sell_amount, quoted_buy_amount) = match kind {
            OrderKind::Sell => (input_amount, estimate.out_amount),
            OrderKind::Buy => (estimate.out_amount, input_amount),
        };
        QuoteResponse {
            solver: estimate.solver,
            quoted_sell_amount,
            quoted_buy_amount,
            gas_amount: estimate.gas as f64,
            verified: estimate.verified,
            supports_fast_path: estimate.supports_fast_path,
            quote_id: estimate.quote_id,
            metadata: QuoteMetadataV1 {
                interactions: estimate.execution.interactions,
                pre_interactions: estimate.execution.pre_interactions,
                jit_orders: estimate.execution.jit_orders,
            }
            .into(),
        }
    };

    let (best, rest) = estimates.into_best_and_rest();

    let competition = QuoteCompetition::new(
        QuoteRequest {
            sell_token: parameters.sell_token,
            buy_token: parameters.buy_token,
            input_amount,
            quote_kind: quote_kind_from_signing_scheme(&parameters.signing_scheme),
            kind,
        },
        into_quote_response(best),
        rest.map(into_quote_response),
        QuoteCompetitionMetadata {
            quote_id,
            fast_path: parameters.fast_path,
            expiration,
            gas_price: effective_gas_price as f64,
            buy_token_price,
            sell_token_price,
            usd_token_price,
        },
    );

    if let OrderQuoteSide::Sell {
        sell_amount: SellAmount::BeforeFee { value: sell_amount },
    } = &parameters.side
    {
        let data = competition.to_quote_data();
        let fee_amount = data
            .fee_parameters
            .fee_with_additional_cost(parameters.additional_cost(data.verified));
        if sell_amount.get().saturating_sub(fee_amount).is_zero() {
            return Err(CalculateQuoteError::SellAmountDoesNotCoverFee { fee_amount });
        }
    }

    Ok(competition)
}

/// Used to store quote metadata in the database.
/// Versioning is used for the backward compatibility.
/// In case new metadata needs to be associated with a quote create a new
/// variant version and apply serde rename attribute with proper number.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "version")]
pub enum QuoteMetadata {
    #[serde(rename = "1.0")]
    V1(QuoteMetadataV1),
}

// Handles deserialization of empty json value {} in metadata column.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(untagged)]
enum QuoteMetadataDeserializationHelper {
    Data(QuoteMetadata),
    Empty {},
}

impl TryInto<serde_json::Value> for QuoteMetadata {
    type Error = serde_json::Error;

    fn try_into(self) -> std::result::Result<serde_json::Value, Self::Error> {
        serde_json::to_value(self)
    }
}

impl TryFrom<serde_json::Value> for QuoteMetadata {
    type Error = serde_json::Error;

    fn try_from(value: serde_json::Value) -> std::result::Result<Self, Self::Error> {
        Ok(match serde_json::from_value(value)? {
            QuoteMetadataDeserializationHelper::Data(value) => value,
            QuoteMetadataDeserializationHelper::Empty {} => Default::default(),
        })
    }
}

impl Default for QuoteMetadata {
    fn default() -> Self {
        Self::V1(Default::default())
    }
}

impl From<QuoteMetadataV1> for QuoteMetadata {
    fn from(val: QuoteMetadataV1) -> Self {
        QuoteMetadata::V1(val)
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteMetadataV1 {
    /// Data provided by the solver in response to /quote request.
    pub interactions: Vec<InteractionData>,
    /// The onchain calls to run before sending user funds to the settlement
    /// contract.
    pub pre_interactions: Vec<InteractionData>,
    /// Orders that were settled outside of the auction.
    pub jit_orders: Vec<dto::JitOrder>,
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy::{
            eips::eip1559::Eip1559Estimation,
            primitives::{Address, U256 as AlloyU256},
        },
        chrono::Utc,
        futures::{FutureExt, StreamExt, stream},
        gas_price_estimation::FakeGasPriceEstimator,
        mockall::{Sequence, predicate::eq},
        model::time,
        number::nonzero::NonZeroU256,
        price_estimation::{
            HEALTHY_PRICE_ESTIMATION_TIME,
            MockCompetitionPriceEstimating,
            RankedEstimates,
            native::MockNativePriceEstimating,
        },
    };

    #[test]
    fn pre_order_data_from_quote_request() {
        let quote_request = OrderQuoteRequest {
            validity: model::quote::Validity::To(0),
            ..Default::default()
        };
        let result = PreOrderData::from(&quote_request);
        let expected = PreOrderData::default();
        assert_eq!(result, expected);
    }

    #[test]
    fn pre_order_data_from_quote_request_with_valid_for() {
        let quote_request = OrderQuoteRequest {
            validity: model::quote::Validity::For(100),
            ..Default::default()
        };
        let result = PreOrderData::from(&quote_request);

        let valid_duration = result.valid_to - time::now_in_epoch_seconds();

        // use time-range to make sure test isn't flaky.
        assert!((95..=105).contains(&valid_duration));
    }

    #[tokio::test]
    async fn compute_sell_before_fee_quote() {
        let now = Utc::now();
        let parameters = QuoteParameters {
            sell_token: Address::from([1; 20]),
            buy_token: Address::from([2; 20]),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::BeforeFee {
                    value: NonZeroU256::try_from(100).unwrap(),
                },
            },
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let gas_price = Eip1559Estimation {
            max_fee_per_gas: 2,
            max_priority_fee_per_gas: 1,
        };

        let mut price_estimator = MockCompetitionPriceEstimating::new();
        price_estimator
            .expect_estimates()
            .withf(|q| {
                **q == price_estimation::Query {
                    verification: Verification {
                        from: Address::from([3; 20]),
                        ..Default::default()
                    },
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::new([2; 20]),
                    in_amount: NonZeroU256::try_from(100).unwrap(),
                    kind: OrderKind::Sell,
                    block_dependent: true,
                    fast_path: false,
                    price_quality: PriceQuality::Verified,
                    timeout: HEALTHY_PRICE_ESTIMATION_TIME,
                }
            })
            .returning(|_| {
                async {
                    Ok(RankedEstimates::new(
                        price_estimation::Estimate {
                            out_amount: U256::from(42),
                            gas: 3,
                            solver: Address::repeat_byte(1),
                            verified: false,
                            supports_fast_path: false,
                            quote_id: Some(1337),
                            execution: Default::default(),
                        },
                        [],
                    ))
                }
                .boxed()
            });

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let sell_token = parameters.sell_token;
                move |q, _| *q == sell_token
            })
            .returning(|_, _| async { Ok(0.2) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let buy_token = parameters.buy_token;
                move |q, _| *q == buy_token
            })
            .returning(|_, _| async { Ok(0.2) }.boxed());
        // The quote also keeps the price of the USD reference token.
        let usd_token = Address::repeat_byte(4);
        native_price_estimator
            .expect_estimate_native_price()
            .withf(move |q, _| *q == usd_token)
            .returning(|_, _| async { Ok(0.4) }.boxed());

        let gas_estimator = FakeGasPriceEstimator::new(gas_price);

        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        storage
            .expect_save()
            .with(eq(QuoteCompetition::new(
                QuoteRequest {
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::repeat_byte(2),
                    input_amount: U256::from(100),
                    quote_kind: QuoteKind::Standard,
                    kind: OrderKind::Sell,
                },
                QuoteResponse {
                    solver: Address::repeat_byte(1),
                    quoted_sell_amount: U256::from(100),
                    quoted_buy_amount: U256::from(42),
                    gas_amount: 3.,
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    metadata: Default::default(),
                },
                [],
                QuoteCompetitionMetadata {
                    quote_id: 1337,
                    fast_path: false,
                    expiration: now + Duration::seconds(60i64),
                    gas_price: 2.,
                    buy_token_price: 0.2,
                    sell_token_price: 0.2,
                    usd_token_price: Some(0.4),
                },
            )))
            .returning(|_| Ok(1337));

        let quoter = OrderQuoter {
            price_estimator: Arc::new(price_estimator),
            native_price_estimator: Arc::new(native_price_estimator),
            gas_estimator: Arc::new(gas_estimator),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: super::Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: usd_token,
        };

        let competition = quoter.calculate_quote(parameters.clone()).await.unwrap();
        let id = quoter.store_quote(competition.clone()).await.unwrap();
        let mut quote = competition.to_final_quote(&parameters);
        quote.id = Some(id);

        assert_eq!(
            quote,
            Quote {
                id: Some(1337),
                data: QuoteData {
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::repeat_byte(2),
                    quoted_sell_amount: U256::from(100),
                    quoted_buy_amount: U256::from(42),
                    fee_parameters: FeeParameters {
                        gas_amount: 3.,
                        gas_price: 2.,
                        sell_token_price: 0.2,
                    },
                    buy_token_price: Some(0.2),
                    usd_token_price: Some(0.4),
                    kind: OrderKind::Sell,
                    expiration: now + chrono::Duration::seconds(60i64),
                    quote_kind: QuoteKind::Standard,
                    solver: Address::repeat_byte(1),
                    verified: false,
                    metadata: Default::default(),
                },
                sell_amount: U256::from(70),
                buy_amount: U256::from(29),
                fee_amount: U256::from(30),
            }
        );
    }

    #[tokio::test]
    async fn compute_sell_after_fee_quote() {
        let now = Utc::now();
        let parameters = QuoteParameters {
            sell_token: Address::from([1; 20]),
            buy_token: Address::from([2; 20]),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::AfterFee {
                    value: NonZeroU256::try_from(100).unwrap(),
                },
            },
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            signing_scheme: QuoteSigningScheme::Eip1271 {
                onchain_order: false,
                verification_gas_limit: 1,
            },
            hook_gas: 2,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let gas_price = Eip1559Estimation {
            max_fee_per_gas: 2,
            max_priority_fee_per_gas: 1,
        };

        let mut price_estimator = MockCompetitionPriceEstimating::new();
        price_estimator
            .expect_estimates()
            .withf(|q| {
                **q == price_estimation::Query {
                    verification: Verification {
                        from: Address::from([3; 20]),
                        ..Default::default()
                    },
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::new([2; 20]),
                    in_amount: NonZeroU256::try_from(100).unwrap(),
                    kind: OrderKind::Sell,
                    block_dependent: true,
                    fast_path: false,
                    price_quality: PriceQuality::Verified,
                    timeout: HEALTHY_PRICE_ESTIMATION_TIME,
                }
            })
            .returning(|_| {
                async {
                    Ok(RankedEstimates::new(
                        price_estimation::Estimate {
                            out_amount: U256::from(42),
                            gas: 3,
                            solver: Address::repeat_byte(1),
                            verified: false,
                            supports_fast_path: false,
                            quote_id: Some(1337),
                            execution: Default::default(),
                        },
                        [],
                    ))
                }
                .boxed()
            });

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let sell_token = parameters.sell_token;
                move |q, _| *q == sell_token
            })
            .returning(|_, _| async { Ok(0.2) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let buy_token = parameters.buy_token;
                move |q, _| *q == buy_token
            })
            .returning(|_, _| async { Ok(0.2) }.boxed());

        let gas_estimator = FakeGasPriceEstimator::new(gas_price);

        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        storage
            .expect_save()
            .with(eq(QuoteCompetition::new(
                QuoteRequest {
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::repeat_byte(2),
                    input_amount: U256::from(100),
                    quote_kind: QuoteKind::Standard,
                    kind: OrderKind::Sell,
                },
                QuoteResponse {
                    solver: Address::repeat_byte(1),
                    quoted_sell_amount: U256::from(100),
                    quoted_buy_amount: U256::from(42),
                    gas_amount: 3.,
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    metadata: Default::default(),
                },
                [],
                QuoteCompetitionMetadata {
                    quote_id: 1337,
                    fast_path: false,
                    expiration: now + chrono::Duration::seconds(60i64),
                    gas_price: 2.,
                    buy_token_price: 0.2,
                    sell_token_price: 0.2,
                    usd_token_price: Some(0.2),
                },
            )))
            .returning(|_| Ok(1337));

        let quoter = OrderQuoter {
            price_estimator: Arc::new(price_estimator),
            native_price_estimator: Arc::new(native_price_estimator),
            gas_estimator: Arc::new(gas_estimator),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: parameters.sell_token,
        };

        let competition = quoter.calculate_quote(parameters.clone()).await.unwrap();
        let id = quoter.store_quote(competition.clone()).await.unwrap();
        let mut quote = competition.to_final_quote(&parameters);
        quote.id = Some(id);

        assert_eq!(
            quote,
            Quote {
                id: Some(1337),
                data: QuoteData {
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::repeat_byte(2),
                    quoted_sell_amount: U256::from(100),
                    quoted_buy_amount: U256::from(42),
                    fee_parameters: FeeParameters {
                        gas_amount: 3.,
                        gas_price: 2.,
                        sell_token_price: 0.2,
                    },
                    buy_token_price: Some(0.2),
                    usd_token_price: Some(0.2),
                    kind: OrderKind::Sell,
                    expiration: now + chrono::Duration::seconds(60i64),
                    quote_kind: QuoteKind::Standard,
                    solver: Address::repeat_byte(1),
                    verified: false,
                    metadata: Default::default(),
                },
                sell_amount: U256::from(100),
                buy_amount: U256::from(42),
                fee_amount: U256::from(60),
            }
        );
    }

    #[tokio::test]
    async fn compute_buy_quote() {
        let now = Utc::now();
        let parameters = QuoteParameters {
            sell_token: Address::from([1; 20]),
            buy_token: Address::from([2; 20]),
            side: OrderQuoteSide::Buy {
                buy_amount_after_fee: NonZeroU256::try_from(42).unwrap(),
            },
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let gas_price = Eip1559Estimation {
            max_fee_per_gas: 2,
            max_priority_fee_per_gas: 1,
        };

        let mut price_estimator = MockCompetitionPriceEstimating::new();
        price_estimator
            .expect_estimates()
            .withf(|q| {
                **q == price_estimation::Query {
                    verification: Verification {
                        from: Address::from([3; 20]),
                        ..Default::default()
                    },
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::new([2; 20]),
                    in_amount: NonZeroU256::try_from(42).unwrap(),
                    kind: OrderKind::Buy,
                    block_dependent: true,
                    fast_path: false,
                    price_quality: PriceQuality::Verified,
                    timeout: HEALTHY_PRICE_ESTIMATION_TIME,
                }
            })
            .returning(|_| {
                async {
                    Ok(RankedEstimates::new(
                        price_estimation::Estimate {
                            out_amount: U256::from(100),
                            gas: 3,
                            solver: Address::repeat_byte(1),
                            verified: false,
                            supports_fast_path: false,
                            quote_id: Some(1337),
                            execution: Default::default(),
                        },
                        [],
                    ))
                }
                .boxed()
            });

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let sell_token = parameters.sell_token;
                move |q, _| *q == sell_token
            })
            .returning(|_, _| async { Ok(0.2) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let buy_token = parameters.buy_token;
                move |q, _| *q == buy_token
            })
            .returning(|_, _| async { Ok(0.2) }.boxed());

        let gas_estimator = FakeGasPriceEstimator::new(gas_price);

        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        storage
            .expect_save()
            .with(eq(QuoteCompetition::new(
                QuoteRequest {
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::repeat_byte(2),
                    input_amount: U256::from(42),
                    quote_kind: QuoteKind::Standard,
                    kind: OrderKind::Buy,
                },
                QuoteResponse {
                    solver: Address::repeat_byte(1),
                    quoted_sell_amount: U256::from(100),
                    quoted_buy_amount: U256::from(42),
                    gas_amount: 3.,
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    metadata: Default::default(),
                },
                [],
                QuoteCompetitionMetadata {
                    quote_id: 1337,
                    fast_path: false,
                    expiration: now + chrono::Duration::seconds(60i64),
                    gas_price: 2.,
                    buy_token_price: 0.2,
                    sell_token_price: 0.2,
                    usd_token_price: Some(0.2),
                },
            )))
            .returning(|_| Ok(1337));

        let quoter = OrderQuoter {
            price_estimator: Arc::new(price_estimator),
            native_price_estimator: Arc::new(native_price_estimator),
            gas_estimator: Arc::new(gas_estimator),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: parameters.sell_token,
        };

        let competition = quoter.calculate_quote(parameters.clone()).await.unwrap();
        let id = quoter.store_quote(competition.clone()).await.unwrap();
        let mut quote = competition.to_final_quote(&parameters);
        quote.id = Some(id);

        assert_eq!(
            quote,
            Quote {
                id: Some(1337),
                data: QuoteData {
                    sell_token: Address::repeat_byte(1),
                    buy_token: Address::repeat_byte(2),
                    quoted_sell_amount: U256::from(100),
                    quoted_buy_amount: U256::from(42),
                    fee_parameters: FeeParameters {
                        gas_amount: 3.,
                        gas_price: 2.,
                        sell_token_price: 0.2,
                    },
                    buy_token_price: Some(0.2),
                    usd_token_price: Some(0.2),
                    kind: OrderKind::Buy,
                    expiration: now + chrono::Duration::seconds(60i64),
                    quote_kind: QuoteKind::Standard,
                    solver: Address::repeat_byte(1),
                    verified: false,
                    metadata: Default::default(),
                },
                sell_amount: U256::from(100),
                buy_amount: U256::from(42),
                fee_amount: U256::from(30),
            }
        );
    }

    #[tokio::test]
    async fn compute_sell_before_fee_quote_insufficient_amount_error() {
        let parameters = QuoteParameters {
            sell_token: Address::from([1; 20]),
            buy_token: Address::from([2; 20]),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::BeforeFee {
                    value: NonZeroU256::try_from(100).unwrap(),
                },
            },
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let gas_price = Eip1559Estimation {
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
        };

        let mut price_estimator = MockCompetitionPriceEstimating::new();
        price_estimator.expect_estimates().returning(|_| {
            async {
                Ok(RankedEstimates::new(
                    price_estimation::Estimate {
                        out_amount: U256::from(100),
                        gas: 200,
                        solver: Address::repeat_byte(1),
                        verified: false,
                        supports_fast_path: false,
                        quote_id: Some(1337),
                        execution: Default::default(),
                    },
                    [],
                ))
            }
            .boxed()
        });

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let sell_token = parameters.sell_token;
                move |q, _| *q == sell_token
            })
            .returning(|_, _| async { Ok(1.) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let buy_token = parameters.buy_token;
                move |q, _| *q == buy_token
            })
            .returning(|_, _| async { Ok(1.) }.boxed());

        let gas_estimator = FakeGasPriceEstimator::new(gas_price);

        let quoter = OrderQuoter {
            price_estimator: Arc::new(price_estimator),
            native_price_estimator: Arc::new(native_price_estimator),
            gas_estimator: Arc::new(gas_estimator),
            storage: Arc::new(storage_allocating_quote_id_generator()),
            now: Arc::new(Utc::now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: parameters.sell_token,
        };

        assert!(matches!(
            quoter.calculate_quote(parameters).await.unwrap_err(),
            CalculateQuoteError::SellAmountDoesNotCoverFee { fee_amount } if fee_amount == U256::from(200),
        ));
    }

    #[tokio::test]
    async fn require_native_price_for_buy_token() {
        let parameters = QuoteParameters {
            sell_token: Address::from([1; 20]),
            buy_token: Address::from([2; 20]),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::BeforeFee {
                    value: NonZeroU256::try_from(100_000).unwrap(),
                },
            },
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let gas_price = Eip1559Estimation {
            max_fee_per_gas: 2,
            max_priority_fee_per_gas: 0,
        };

        let mut price_estimator = MockCompetitionPriceEstimating::new();
        price_estimator.expect_estimates().returning(|_| {
            async {
                Ok(RankedEstimates::new(
                    price_estimation::Estimate {
                        out_amount: U256::from(100),
                        gas: 200,
                        solver: Address::repeat_byte(1),
                        verified: false,
                        supports_fast_path: false,
                        quote_id: Some(1337),
                        execution: Default::default(),
                    },
                    [],
                ))
            }
            .boxed()
        });

        let mut native_price_estimator = MockNativePriceEstimating::new();
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let sell_token = parameters.sell_token;
                move |q, _| *q == sell_token
            })
            .returning(|_, _| async { Ok(1.) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .withf({
                let buy_token = parameters.buy_token;
                move |q, _| *q == buy_token
            })
            .returning(|_, _| async { Err(PriceEstimationError::NoLiquidity) }.boxed());

        let gas_estimator = FakeGasPriceEstimator::new(gas_price);

        let quoter = OrderQuoter {
            price_estimator: Arc::new(price_estimator),
            native_price_estimator: Arc::new(native_price_estimator),
            gas_estimator: Arc::new(gas_estimator),
            storage: Arc::new(storage_allocating_quote_id_generator()),
            now: Arc::new(Utc::now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: parameters.sell_token,
        };

        assert!(matches!(
            quoter.calculate_quote(parameters).await.unwrap_err(),
            CalculateQuoteError::Price {
                estimator_kind: EstimatorKind::NativeBuy,
                source: PriceEstimationError::NoLiquidity
            },
        ));
    }

    #[tokio::test]
    async fn finds_quote_by_id() {
        let now = Utc::now();
        let quote_id = 42;
        let parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            sell_amount: U256::from(85),
            buy_amount: U256::from(40),
            fee_amount: U256::from(15),
            kind: OrderKind::Sell,
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            fast_path: false,
        };

        let stored = QuoteData {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            quoted_sell_amount: U256::from(100),
            quoted_buy_amount: U256::from(42),
            fee_parameters: FeeParameters {
                gas_amount: 3.,
                gas_price: 2.,
                sell_token_price: 0.2,
            },
            buy_token_price: Some(0.2),
            usd_token_price: None,
            kind: OrderKind::Sell,
            expiration: now + chrono::Duration::seconds(10),
            quote_kind: QuoteKind::Standard,
            solver: Address::repeat_byte(1),
            verified: false,
            metadata: Default::default(),
        };
        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        {
            let stored = stored.clone();
            storage
                .expect_get()
                .with(eq(42))
                .returning(move |_| Ok(Some(stored.clone())));
        }

        let quoter = OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(MockNativePriceEstimating::new()),
            gas_estimator: Arc::new(FakeGasPriceEstimator::default()),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: Address::ZERO,
        };

        assert_eq!(
            quoter.find_quote(Some(quote_id), parameters).await.unwrap(),
            Quote {
                id: Some(42),
                data: stored,
                sell_amount: U256::from(85),
                // Allows for "out-of-price" buy amounts. This means that order
                // be used for providing liquidity at a premium over current
                // market price.
                buy_amount: U256::from(35),
                fee_amount: U256::from(30),
            }
        );
    }

    #[tokio::test]
    async fn finds_quote_with_sell_amount_after_fee() {
        let now = Utc::now();
        let quote_id = 42;
        let parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            sell_amount: U256::from(100),
            buy_amount: U256::from(40),
            fee_amount: U256::from(30),
            kind: OrderKind::Sell,
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            fast_path: false,
        };

        let stored = QuoteData {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            quoted_sell_amount: U256::from(100),
            quoted_buy_amount: U256::from(42),
            fee_parameters: FeeParameters {
                gas_amount: 3.,
                gas_price: 2.,
                sell_token_price: 0.2,
            },
            buy_token_price: Some(0.2),
            usd_token_price: None,
            kind: OrderKind::Sell,
            expiration: now + chrono::Duration::seconds(10),
            quote_kind: QuoteKind::Standard,
            solver: Address::repeat_byte(1),
            verified: false,
            metadata: Default::default(),
        };
        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        {
            let stored = stored.clone();
            storage
                .expect_get()
                .with(eq(42))
                .returning(move |_| Ok(Some(stored.clone())));
        }

        let quoter = OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(MockNativePriceEstimating::new()),
            gas_estimator: Arc::new(FakeGasPriceEstimator::default()),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: Address::ZERO,
        };

        assert_eq!(
            quoter.find_quote(Some(quote_id), parameters).await.unwrap(),
            Quote {
                id: Some(42),
                data: stored,
                sell_amount: U256::from(100),
                buy_amount: U256::from(42),
                fee_amount: U256::from(30),
            }
        );
    }

    #[tokio::test]
    async fn finds_quote_by_parameters() {
        let now = Utc::now();
        let parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            sell_amount: U256::from(110),
            buy_amount: U256::from(42),
            fee_amount: U256::from(30),
            kind: OrderKind::Buy,
            signing_scheme: QuoteSigningScheme::Eip712,
            hook_gas: 0,
            verification: Verification {
                from: Address::from([3; 20]),
                ..Default::default()
            },
            fast_path: false,
        };

        let stored = QuoteData {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            quoted_sell_amount: U256::from(100),
            quoted_buy_amount: U256::from(42),
            fee_parameters: FeeParameters {
                gas_amount: 3.,
                gas_price: 2.,
                sell_token_price: 0.2,
            },
            buy_token_price: Some(0.2),
            usd_token_price: None,
            kind: OrderKind::Buy,
            expiration: now + chrono::Duration::seconds(10),
            quote_kind: QuoteKind::Standard,
            solver: Address::repeat_byte(1),
            verified: false,
            metadata: Default::default(),
        };
        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        {
            let stored = stored.clone();
            storage
                .expect_find()
                .with(eq(parameters.clone()), eq(now))
                .returning(move |_, _| Ok(Some((42, stored.clone()))));
        }

        let quoter = OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(MockNativePriceEstimating::new()),
            gas_estimator: Arc::new(FakeGasPriceEstimator::default()),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: Address::ZERO,
        };

        assert_eq!(
            quoter.find_quote(None, parameters).await.unwrap(),
            Quote {
                id: Some(42),
                data: stored,
                sell_amount: U256::from(100),
                buy_amount: U256::from(42),
                fee_amount: U256::from(30),
            }
        );
    }

    #[tokio::test]
    async fn find_invalid_quote_error() {
        let now = Utc::now();
        let parameters = QuoteSearchParameters {
            sell_token: Address::repeat_byte(1),
            ..Default::default()
        };

        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        let mut sequence = Sequence::new();
        storage
            .expect_get()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(move |_| {
                Ok(Some(QuoteData {
                    sell_token: Address::repeat_byte(2),
                    expiration: now,
                    ..Default::default()
                }))
            });
        storage
            .expect_get()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(move |_| {
                Ok(Some(QuoteData {
                    sell_token: Address::repeat_byte(1),
                    expiration: now - chrono::Duration::seconds(1),
                    ..Default::default()
                }))
            });

        let quoter = OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(MockNativePriceEstimating::new()),
            gas_estimator: Arc::new(FakeGasPriceEstimator::default()),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: Address::ZERO,
        };

        assert!(matches!(
            quoter
                .find_quote(Some(0), parameters.clone())
                .await
                .unwrap_err(),
            FindQuoteError::ParameterMismatch(_),
        ));
        assert!(matches!(
            quoter.find_quote(Some(0), parameters).await.unwrap_err(),
            FindQuoteError::Expired(_),
        ));
    }

    #[tokio::test]
    async fn find_quote_error_when_not_found() {
        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        storage.expect_get().returning(move |_| Ok(None));
        storage.expect_find().returning(move |_, _| Ok(None));

        let quoter = OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(MockNativePriceEstimating::new()),
            gas_estimator: Arc::new(FakeGasPriceEstimator::default()),
            storage: Arc::new(storage),
            now: Arc::new(Utc::now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: Address::ZERO,
        };

        assert!(matches!(
            quoter
                .find_quote(Some(0), Default::default())
                .await
                .unwrap_err(),
            FindQuoteError::NotFound(Some(0)),
        ));
        assert!(matches!(
            quoter
                .find_quote(None, Default::default())
                .await
                .unwrap_err(),
            FindQuoteError::NotFound(None),
        ));
    }

    #[test]
    fn check_quote_metadata_format() {
        let q: QuoteMetadata = QuoteMetadataV1 {
            interactions: vec![
                InteractionData {
                    target: Address::from_slice(&[1; 20]),
                    value: U256::ONE,
                    call_data: vec![1],
                },
                InteractionData {
                    target: Address::from_slice(&[2; 20]),
                    value: U256::from(2),
                    call_data: vec![2],
                },
            ],
            pre_interactions: vec![
                InteractionData {
                    target: Address::from_slice(&[3; 20]),
                    value: U256::from(3),
                    call_data: vec![3],
                },
                InteractionData {
                    target: Address::from_slice(&[4; 20]),
                    value: U256::from(4),
                    call_data: vec![4],
                },
            ],
            jit_orders: vec![dto::JitOrder {
                buy_token: Address::repeat_byte(4),
                sell_token: Address::repeat_byte(5),
                sell_amount: U256::from(10),
                buy_amount: U256::from(20),
                executed_amount: U256::from(11),
                receiver: Address::repeat_byte(6).into(),
                valid_to: 1734084318,
                app_data: Default::default(),
                side: dto::Side::Sell,
                partially_fillable: false,
                sell_token_source: model::order::SellTokenSource::External,
                buy_token_destination: model::order::BuyTokenDestination::Internal,
                signature: vec![1; 16],
                signing_scheme: model::signature::SigningScheme::Eip712,
            }],
        }
        .into();
        let v = serde_json::to_value(q).unwrap();

        let req: serde_json::Value = serde_json::from_str(
            r#"
        {"version":"1.0",
         "interactions":[
         {"target":"0x0101010101010101010101010101010101010101","value":"1","callData":"0x01"},
         {"target":"0x0202020202020202020202020202020202020202","value":"2","callData":"0x02"}],
         "preInteractions":[
         {"target":"0x0303030303030303030303030303030303030303","value":"3","callData":"0x03"},
         {"target":"0x0404040404040404040404040404040404040404","value":"4","callData":"0x04"}],
         "jitOrders":[{"appData": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "buyAmount": "20", "buyToken": "0x0404040404040404040404040404040404040404", "buyTokenDestination": "internal",
            "executedAmount": "11", "partiallyFillable": false, "receiver": "0x0606060606060606060606060606060606060606",
            "sellAmount": "10", "sellToken": "0x0505050505050505050505050505050505050505", "sellTokenSource": "external",
            "side": "sell", "signature": "0x01010101010101010101010101010101", "signingScheme": "eip712", "validTo": 1734084318}]
        }"#,
        )
        .unwrap();

        assert_eq!(req, v);
    }

    #[test]
    fn check_quote_metadata_deserialize_from_empty_json() {
        let empty_json: serde_json::Value = serde_json::from_str("{}").unwrap();
        let metadata: QuoteMetadata = empty_json.try_into().unwrap();
        // Empty json is converted to QuoteMetadata default value
        assert_eq!(metadata, QuoteMetadata::default());
    }

    #[test]
    fn check_quote_metadata_deserialize_from_v1_json() {
        let v1: serde_json::Value = serde_json::from_str(
            r#"
        {"version":"1.0",
        "interactions":[
        {"target":"0x0101010101010101010101010101010101010101","value":"1","callData":"0x01"},
        {"target":"0x0202020202020202020202020202020202020202","value":"2","callData":"0x02"}],
        "preInteractions":[
        {"target":"0x0303030303030303030303030303030303030303","value":"3","callData":"0x03"},
        {"target":"0x0404040404040404040404040404040404040404","value":"4","callData":"0x04"}],
        "jitOrders":[{"appData": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "buyAmount": "20", "buyToken": "0x0404040404040404040404040404040404040404", "buyTokenDestination": "internal",
            "executedAmount": "11", "partiallyFillable": false, "receiver": "0x0606060606060606060606060606060606060606",
            "sellAmount": "10", "sellToken": "0x0505050505050505050505050505050505050505", "sellTokenSource": "external",
            "side": "sell", "signature": "0x01010101010101010101010101010101", "signingScheme": "eip712", "validTo": 1734084318},
            {"appData": "0x0ddeb6e4a814908832cc25d11311c514e7efe6af3c9bafeb0d241129cf7f4d83",
            "buyAmount": "100", "buyToken": "0x0606060606060606060606060606060606060606", "buyTokenDestination": "erc20",
            "executedAmount": "99", "partiallyFillable": true, "receiver": "0x0303030303030303030303030303030303030303",
            "sellAmount": "10", "sellToken": "0x0101010101010101010101010101010101010101", "sellTokenSource": "erc20",
            "side": "buy", "signature": "0x01010101010101010101010101010101", "signingScheme": "eip1271", "validTo": 1734085109}]
        }"#,
        )
        .unwrap();
        let metadata: QuoteMetadata = v1.try_into().unwrap();

        match metadata {
            QuoteMetadata::V1(v1) => {
                assert_eq!(v1.interactions.len(), 2);
                assert_eq!(v1.pre_interactions.len(), 2);
                assert_eq!(v1.jit_orders.len(), 2);
            }
        }
    }

    #[test]
    fn assemble_quote_data_sell_order() {
        let expiration = Utc::now() + chrono::Duration::seconds(60);
        let parameters = QuoteParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::AfterFee {
                    value: NonZeroU256::try_from(100).unwrap(),
                },
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            verification: Default::default(),
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let estimate = price_estimation::Estimate {
            out_amount: AlloyU256::from(42),
            gas: 3,
            solver: Address::repeat_byte(7),
            verified: true,
            supports_fast_path: false,
            quote_id: Some(1337),
            execution: Default::default(),
        };

        let competition = assemble_quote_data(
            &parameters,
            RankedEstimates::new(estimate, std::iter::empty()),
            2,
            0.5,
            0.5,
            None,
            expiration,
            1337,
        )
        .unwrap();
        let data = competition.to_quote_data();

        assert_eq!(data.sell_token, Address::repeat_byte(1));
        assert_eq!(data.buy_token, Address::repeat_byte(2));
        assert_eq!(data.quoted_sell_amount, AlloyU256::from(100));
        assert_eq!(data.quoted_buy_amount, AlloyU256::from(42));
        assert_eq!(data.kind, OrderKind::Sell);
        assert_eq!(data.expiration, expiration);
        assert_eq!(data.quote_kind, QuoteKind::Standard);
        assert_eq!(data.solver, Address::repeat_byte(7));
        assert!(data.verified);
        assert_eq!(
            data.fee_parameters,
            FeeParameters {
                gas_amount: 3.,
                gas_price: 2.,
                sell_token_price: 0.5,
            }
        );
        assert_eq!(data.metadata, QuoteMetadata::default());
    }

    #[test]
    fn assemble_quote_data_buy_order() {
        // Buy orders flip the assignment: the estimate's out_amount is the
        // quoted sell amount, and the requested buy amount is fixed.
        let expiration = Utc::now() + chrono::Duration::seconds(60);
        let parameters = QuoteParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            side: OrderQuoteSide::Buy {
                buy_amount_after_fee: NonZeroU256::try_from(100).unwrap(),
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            verification: Default::default(),
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let estimate = price_estimation::Estimate {
            out_amount: AlloyU256::from(42),
            gas: 3,
            solver: Address::repeat_byte(7),
            verified: false,
            supports_fast_path: false,
            quote_id: Some(1337),
            execution: Default::default(),
        };

        let competition = assemble_quote_data(
            &parameters,
            RankedEstimates::new(estimate, std::iter::empty()),
            2,
            0.5,
            0.5,
            None,
            expiration,
            1337,
        )
        .unwrap();
        let data = competition.to_quote_data();

        assert_eq!(data.quoted_sell_amount, AlloyU256::from(42));
        assert_eq!(data.quoted_buy_amount, AlloyU256::from(100));
        assert_eq!(data.kind, OrderKind::Buy);
        assert!(!data.verified);
    }

    // Helpers shared by the streaming tests below.
    fn make_streaming_quoter(
        streaming_estimator: price_estimation::MockStreamingPriceEstimating,
        native_price_estimator: MockNativePriceEstimating,
        gas_price: alloy::eips::eip1559::Eip1559Estimation,
        now: chrono::DateTime<Utc>,
    ) -> OrderQuoter {
        let next_id = std::sync::atomic::AtomicI64::new(1);
        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        storage
            .expect_save()
            .times(0..)
            .returning(move |_| Ok(next_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));

        OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(native_price_estimator),
            gas_estimator: Arc::new(FakeGasPriceEstimator::new(gas_price)),
            storage: Arc::new(storage),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: Some(Arc::new(streaming_estimator)),
            // The sell token of the streaming tests: their native price mocks
            // give its price.
            usd_reference_token: Address::repeat_byte(1),
        }
    }

    fn default_streaming_params() -> QuoteParameters {
        QuoteParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::AfterFee {
                    value: number::nonzero::NonZeroU256::try_from(1000).unwrap(),
                },
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            verification: Default::default(),
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        }
    }

    fn setup_native_price_mock(
        native_price_estimator: &mut MockNativePriceEstimating,
        sell_token: Address,
        buy_token: Address,
    ) {
        native_price_estimator
            .expect_estimate_native_price()
            .withf(move |t, _| *t == sell_token)
            .returning(|_, _| async { Ok(1.0) }.boxed());
        native_price_estimator
            .expect_estimate_native_price()
            .withf(move |t, _| *t == buy_token)
            .returning(|_, _| async { Ok(1.0) }.boxed());
    }

    #[tokio::test]
    async fn streaming_two_good_estimates_yields_two_quotes() {
        let params = default_streaming_params();
        let gas_price = alloy::eips::eip1559::Eip1559Estimation {
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
        };
        let now = Utc::now();

        let mut native_price_estimator = MockNativePriceEstimating::new();
        setup_native_price_mock(
            &mut native_price_estimator,
            params.sell_token,
            params.buy_token,
        );

        let mut streaming_estimator = price_estimation::MockStreamingPriceEstimating::new();
        streaming_estimator.expect_estimate_stream().returning(|_| {
            stream::iter([
                Ok(price_estimation::Estimate {
                    out_amount: AlloyU256::from(500),
                    gas: 10,
                    solver: Address::repeat_byte(1),
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    execution: Default::default(),
                }),
                Ok(price_estimation::Estimate {
                    out_amount: AlloyU256::from(600),
                    gas: 20,
                    solver: Address::repeat_byte(2),
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    execution: Default::default(),
                }),
            ])
            .boxed()
        });

        let quoter =
            make_streaming_quoter(streaming_estimator, native_price_estimator, gas_price, now);
        let mut stream = quoter
            .calculate_quote_stream(params)
            .await
            .expect("stream setup must succeed");

        let q1 = stream.next().await.expect("first quote").expect("ok");
        let q2 = stream.next().await.expect("second quote").expect("ok");
        assert!(stream.next().await.is_none());

        assert_eq!(q1.id, Some(1));
        assert_eq!(q2.id, Some(2));
        assert_eq!(q1.data.quoted_buy_amount, AlloyU256::from(500));
        assert_eq!(q2.data.quoted_buy_amount, AlloyU256::from(600));
    }

    #[tokio::test]
    async fn streaming_drops_unusable_estimates() {
        let params = default_streaming_params();
        let gas_price = alloy::eips::eip1559::Eip1559Estimation {
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
        };
        let now = Utc::now();

        let mut native_price_estimator = MockNativePriceEstimating::new();
        setup_native_price_mock(
            &mut native_price_estimator,
            params.sell_token,
            params.buy_token,
        );

        let mut streaming_estimator = price_estimation::MockStreamingPriceEstimating::new();
        streaming_estimator.expect_estimate_stream().returning(|_| {
            stream::iter([
                Ok(price_estimation::Estimate {
                    out_amount: AlloyU256::from(400),
                    gas: 10,
                    solver: Address::repeat_byte(1),
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    execution: Default::default(),
                }),
                // zero gas - must be dropped silently
                Ok(price_estimation::Estimate {
                    out_amount: AlloyU256::from(400),
                    gas: 0,
                    solver: Address::repeat_byte(2),
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    execution: Default::default(),
                }),
                // zero out_amount - must be dropped silently
                Ok(price_estimation::Estimate {
                    out_amount: AlloyU256::ZERO,
                    gas: 10,
                    solver: Address::repeat_byte(3),
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    execution: Default::default(),
                }),
            ])
            .boxed()
        });

        let quoter =
            make_streaming_quoter(streaming_estimator, native_price_estimator, gas_price, now);
        let mut stream = quoter
            .calculate_quote_stream(params)
            .await
            .expect("stream setup must succeed");

        let q1 = stream.next().await.expect("first quote").expect("ok");
        assert_eq!(q1.data.quoted_buy_amount, AlloyU256::from(400));
        assert!(
            stream.next().await.is_none(),
            "estimates with zero gas or zero out_amount must be dropped"
        );
    }

    #[tokio::test]
    async fn quote_keeps_the_usd_reference_token_price() {
        let params = default_streaming_params();
        let usd_token = Address::repeat_byte(3);
        // The first quote of a quoter whose estimator gives `price` for the
        // USD reference token.
        let usd_token_price = async |price: Result<f64, PriceEstimationError>| {
            let mut native_price_estimator = MockNativePriceEstimating::new();
            setup_native_price_mock(
                &mut native_price_estimator,
                params.sell_token,
                params.buy_token,
            );
            native_price_estimator
                .expect_estimate_native_price()
                .withf(move |token, _| *token == usd_token)
                .returning(move |_, _| std::future::ready(price.clone()).boxed());
            let mut streaming_estimator = price_estimation::MockStreamingPriceEstimating::new();
            streaming_estimator.expect_estimate_stream().returning(|_| {
                stream::iter([Ok(price_estimation::Estimate {
                    out_amount: AlloyU256::from(400),
                    gas: 10,
                    solver: Address::repeat_byte(1),
                    verified: false,
                    supports_fast_path: false,
                    quote_id: Some(1337),
                    execution: Default::default(),
                })])
                .boxed()
            });
            let gas_price = alloy::eips::eip1559::Eip1559Estimation {
                max_fee_per_gas: 1,
                max_priority_fee_per_gas: 0,
            };
            let mut quoter = make_streaming_quoter(
                streaming_estimator,
                native_price_estimator,
                gas_price,
                Utc::now(),
            );
            quoter.usd_reference_token = usd_token;
            let mut stream = quoter.calculate_quote_stream(params.clone()).await.unwrap();
            let quote = stream.next().await.unwrap().unwrap();
            quote.data.usd_token_price
        };

        assert_eq!(usd_token_price(Ok(0.25)).await, Some(0.25));
        // A quote does not fail without the price of USD.
        assert_eq!(
            usd_token_price(Err(PriceEstimationError::NoLiquidity)).await,
            None
        );
    }

    #[tokio::test]
    async fn streaming_returns_error_when_estimator_not_configured() {
        let params = default_streaming_params();
        let now = Utc::now();

        // Build a quoter without calling with_streaming_estimator.
        let quoter = OrderQuoter {
            price_estimator: Arc::new(MockCompetitionPriceEstimating::new()),
            native_price_estimator: Arc::new(MockNativePriceEstimating::new()),
            gas_estimator: Arc::new(FakeGasPriceEstimator::default()),
            storage: Arc::new(storage_allocating_quote_id_generator()),
            now: Arc::new(now),
            validity: Validity::default(),
            default_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            max_quote_timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            streaming_price_estimator: None,
            usd_reference_token: Address::ZERO,
        };

        let result = quoter.calculate_quote_stream(params).await;
        assert!(
            matches!(result, Err(CalculateQuoteError::Other(_))),
            "expected Other error when streaming estimator not configured",
        );
    }

    #[tokio::test]
    async fn streaming_before_fee_scales_sell_and_buy_amounts() {
        // sell_before_fee = 1000, gas = 10, gas_price = 1, sell_token_price =
        // 1.0 fee = ceil((10 * 1) / 1.0) = 10
        // sell_amount = 1000 - 10 = 990
        // buy_amount = 500 * 990 / 1000 = 495
        let params = QuoteParameters {
            sell_token: Address::repeat_byte(1),
            buy_token: Address::repeat_byte(2),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::BeforeFee {
                    value: number::nonzero::NonZeroU256::try_from(1000).unwrap(),
                },
            },
            signing_scheme: QuoteSigningScheme::Eip712,
            verification: Default::default(),
            hook_gas: 0,
            fast_path: false,
            price_quality: PriceQuality::Verified,
            timeout: None,
        };
        let gas_price = alloy::eips::eip1559::Eip1559Estimation {
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
        };
        let now = Utc::now();

        let mut native_price_estimator = MockNativePriceEstimating::new();
        setup_native_price_mock(
            &mut native_price_estimator,
            params.sell_token,
            params.buy_token,
        );

        let mut streaming_estimator = price_estimation::MockStreamingPriceEstimating::new();
        streaming_estimator.expect_estimate_stream().returning(|_| {
            stream::iter([Ok(price_estimation::Estimate {
                out_amount: AlloyU256::from(500),
                gas: 10,
                solver: Address::repeat_byte(1),
                verified: false,
                supports_fast_path: false,
                quote_id: Some(1337),
                execution: Default::default(),
            })])
            .boxed()
        });

        let quoter =
            make_streaming_quoter(streaming_estimator, native_price_estimator, gas_price, now);
        let mut s = quoter
            .calculate_quote_stream(params)
            .await
            .expect("stream setup must succeed");

        let q = s.next().await.expect("quote").expect("ok");
        assert!(s.next().await.is_none());

        assert_eq!(q.sell_amount, AlloyU256::from(990));
        assert_eq!(q.buy_amount, AlloyU256::from(495));
        assert_eq!(q.fee_amount, AlloyU256::from(10));
    }

    #[tokio::test]
    async fn streaming_defers_fee_error_until_no_quote_succeeds() {
        // sell_before_fee = 100, gas_price = 1, sell_token_price = 1.0, so
        // fee = ceil(gas * 1 / 1.0) = gas. A gas of 2000 saturates 100 - 2000
        // to 0 -> SellAmountDoesNotCoverFee; a gas of 10 leaves 90 -> a
        // good quote.
        fn params() -> QuoteParameters {
            QuoteParameters {
                sell_token: Address::repeat_byte(1),
                buy_token: Address::repeat_byte(2),
                side: OrderQuoteSide::Sell {
                    sell_amount: SellAmount::BeforeFee {
                        value: number::nonzero::NonZeroU256::try_from(100).unwrap(),
                    },
                },
                signing_scheme: QuoteSigningScheme::Eip712,
                verification: Default::default(),
                hook_gas: 0,
                fast_path: false,
                price_quality: PriceQuality::Verified,
                timeout: None,
            }
        }
        fn estimate(gas: u64) -> price_estimation::Estimate {
            price_estimation::Estimate {
                out_amount: AlloyU256::from(500),
                gas,
                solver: Address::repeat_byte(1),
                verified: false,
                supports_fast_path: false,
                quote_id: Some(1337),
                execution: Default::default(),
            }
        }
        let gas_price = alloy::eips::eip1559::Eip1559Estimation {
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
        };
        let now = Utc::now();

        let make = |results: Vec<price_estimation::PriceEstimateResult>| {
            let params = params();
            let mut native_price_estimator = MockNativePriceEstimating::new();
            setup_native_price_mock(
                &mut native_price_estimator,
                params.sell_token,
                params.buy_token,
            );
            let mut streaming_estimator = price_estimation::MockStreamingPriceEstimating::new();
            streaming_estimator
                .expect_estimate_stream()
                .return_once(move |_| stream::iter(results).boxed());
            let quoter =
                make_streaming_quoter(streaming_estimator, native_price_estimator, gas_price, now);
            (quoter, params)
        };

        let assert_sell_amount_error = |err: CalculateQuoteError| {
            assert!(
                matches!(
                    err,
                    CalculateQuoteError::SellAmountDoesNotCoverFee { fee_amount }
                        if fee_amount == U256::from(2000)
                ),
                "expected SellAmountDoesNotCoverFee, got {err:?}",
            );
        };

        // Only a fee-exceeding estimate: the deferred error surfaces at the
        // end.
        let (quoter, params) = make(vec![Ok(estimate(2000))]);
        let mut s = quoter
            .calculate_quote_stream(params)
            .await
            .expect("stream setup must succeed");
        assert_sell_amount_error(s.next().await.expect("error item").unwrap_err());
        assert!(s.next().await.is_none());

        // A later quote covers its fee: the deferred error is suppressed and
        // only the good quote is yielded.
        let (quoter, params) = make(vec![Ok(estimate(2000)), Ok(estimate(10))]);
        let mut s = quoter
            .calculate_quote_stream(params)
            .await
            .expect("stream setup must succeed");
        let q = s.next().await.expect("quote").expect("ok");
        assert_eq!(q.sell_amount, AlloyU256::from(90));
        assert!(
            s.next().await.is_none(),
            "the deferred fee error must not be yielded once a quote succeeds",
        );

        // A fee-exceeding quote plus a terminal estimator error: the more
        // specific SellAmountDoesNotCoverFee must win over the estimator error.
        let (quoter, params) = make(vec![
            Ok(estimate(2000)),
            Err(price_estimation::PriceEstimationError::NoLiquidity),
        ]);
        let mut s = quoter
            .calculate_quote_stream(params)
            .await
            .expect("stream setup must succeed");
        assert_sell_amount_error(s.next().await.expect("error item").unwrap_err());
        assert!(s.next().await.is_none());
    }

    #[test]
    fn hook_gas_only_added_for_unverified_quotes() {
        let parameters = QuoteParameters {
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::AfterFee {
                    value: NonZeroU256::try_from(1_000_000).unwrap(),
                },
            },
            signing_scheme: QuoteSigningScheme::Eip1271 {
                onchain_order: false,
                verification_gas_limit: 30_000,
            },
            // Hook gas limits declared in the app data.
            hook_gas: 50_000,
            ..Default::default()
        };

        let competition = |verified| {
            QuoteCompetition::new(
                QuoteRequest::default(),
                QuoteResponse {
                    quoted_sell_amount: U256::from(1_000_000),
                    quoted_buy_amount: U256::from(1_000_000),
                    gas_amount: 100_000.,
                    verified,
                    ..Default::default()
                },
                [],
                QuoteCompetitionMetadata {
                    gas_price: 1.,
                    sell_token_price: 1.,
                    ..Default::default()
                },
            )
        };

        // Unverified quotes budget ERC-1271 and hook gas on top of the
        // solver's gas estimate.
        let quote = competition(false).to_final_quote(&parameters);
        assert_eq!(quote.fee_amount, U256::from(180_000));

        // Verified quotes already executed the hooks in the simulation whose
        // gas usage they report, so only the (never simulated) ERC-1271
        // verification gas is added on top.
        let quote = competition(true).to_final_quote(&parameters);
        assert_eq!(quote.fee_amount, U256::from(130_000));
    }

    #[test]
    fn stored_quote_keeps_its_native_prices() {
        let competition = QuoteCompetition::new(
            QuoteRequest::default(),
            QuoteResponse::default(),
            [],
            QuoteCompetitionMetadata {
                sell_token_price: 0.2,
                buy_token_price: 0.4,
                usd_token_price: Some(0.6),
                ..Default::default()
            },
        );
        let row = crate::event_storing_helpers::create_quote_row(&competition).unwrap();
        let stored = QuoteData::try_from(row).unwrap();
        assert_eq!(stored, competition.to_quote_data());
        assert_eq!(stored.fee_parameters.sell_token_price, 0.2);
        assert_eq!(stored.buy_token_price, Some(0.4));
        assert_eq!(stored.usd_token_price, Some(0.6));
    }

    /// Storage mock that only hands out quote ids, for tests that never get
    /// as far as storing a quote.
    fn storage_allocating_quote_id_generator() -> MockQuoteStoring {
        let mut storage = MockQuoteStoring::new();
        storage.expect_next_quote_id().returning(|| Ok(1337));
        storage
    }
}
