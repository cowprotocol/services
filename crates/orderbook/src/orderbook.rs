use {
    crate::{
        database::orders::{InsertionError, OrderStoring},
        dto::{self, OrderSimulationRequest, OrderSimulationResult},
        solver_competition::LoadSolverCompetitionError,
    },
    alloy::primitives::{Address, B256, keccak256},
    anyhow::{Context, Result, anyhow},
    app_data::{AppDataHash, Validator},
    bigdecimal::ToPrimitive,
    chrono::Utc,
    database::order_events::OrderEventLabel,
    model::{
        DomainSeparator,
        order::{
            Order,
            OrderCancellation,
            OrderCreation,
            OrderCreationAppData,
            OrderData,
            OrderStatus,
            OrderUid,
            SignedOrderCancellations,
        },
        quote::QuoteId,
    },
    num::BigUint,
    observe::metrics::LivenessChecking,
    shared::{
        fee::FeeParameters,
        order_quoting::Quote,
        order_validation::{
            Amounts,
            OrderValidating,
            ValidationError,
            is_order_outside_market_price,
        },
    },
    simulator::simulation_builder::{self, SettlementSimulator},
    std::{borrow::Cow, sync::Arc},
    thiserror::Error,
    tracing::instrument,
};

#[derive(prometheus_metric_storage::MetricStorage, Clone, Debug)]
#[metric(subsystem = "orderbook")]
struct Metrics {
    /// Counter for measuring order statistics.
    #[metric(labels("kind", "operation"))]
    orders: prometheus::IntCounterVec,
}

enum OrderOperation {
    Created,
    Cancelled,
}

impl OrderOperation {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Whether an order's limit price was within the quote when it was submitted.
enum MarketPosition {
    InMarket,
    OutOfMarket,
}

impl MarketPosition {
    /// The metric label values keep the historic `market`/`limit` naming.
    fn as_str(&self) -> &'static str {
        match self {
            Self::InMarket => "market",
            Self::OutOfMarket => "limit",
        }
    }
}

impl Metrics {
    fn get() -> &'static Self {
        Self::instance(observe::metrics::get_storage_registry())
            .expect("unexpected error getting metrics instance")
    }

    fn on_order_operation(order: &Order, operation: OrderOperation) {
        let position = if order.metadata.quote.as_ref().is_some_and(|quote| {
            // Check if the order at the submission time was "in market"
            !is_order_outside_market_price(
                &Amounts {
                    sell: order.data.sell_amount,
                    buy: order.data.buy_amount,
                    fee: order.data.fee_amount,
                },
                &Amounts {
                    sell: quote.sell_amount,
                    buy: quote.buy_amount,
                    fee: FeeParameters {
                        // safe to unwrap as these values were converted from
                        // f64 previously
                        gas_amount: quote.gas_amount.to_f64().unwrap(),
                        gas_price: quote.gas_price.to_f64().unwrap(),
                        sell_token_price: quote.sell_token_price.to_f64().unwrap(),
                    }
                    .fee(),
                },
                order.data.kind,
            )
        }) {
            MarketPosition::InMarket
        } else {
            MarketPosition::OutOfMarket
        };
        Self::get()
            .orders
            .with_label_values(&[position.as_str(), operation.as_str()])
            .inc();
    }

    // Resets all the counters to 0 so we can always use them in Grafana
    // queries.
    fn initialize() {
        let metrics = Self::get();
        for op in &[OrderOperation::Created, OrderOperation::Cancelled] {
            for position in &[MarketPosition::InMarket, MarketPosition::OutOfMarket] {
                metrics
                    .orders
                    .with_label_values(&[position.as_str(), op.as_str()])
                    .reset();
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum AddOrderError {
    #[error("unable to find an existing order: {0}")]
    OrderNotFound(#[source] OrderCancellationError),
    #[error("duplicated order")]
    DuplicatedOrder,
    #[error("{0:?}")]
    OrderValidation(ValidationError),
    #[error("database error: {0}")]
    Database(#[from] anyhow::Error),
    #[error("invalid appData format")]
    InvalidAppData(#[source] anyhow::Error),
    #[error("the new order is not a valid replacement for the old one: {0}")]
    InvalidReplacement(#[source] OrderReplacementError),
    #[error(
        "contract app data {contract_app_data:?} is associated with full app data {existing:?} \
         which is different from the provided {provided:?}"
    )]
    AppDataMismatch {
        contract_app_data: AppDataHash,
        provided: String,
        existing: String,
    },
    #[error("quote metadata failed to serialize as json, error: {0}")]
    MetadataSerializationFailed(serde_json::Error),
}

impl AddOrderError {
    fn from_insertion(err: InsertionError, order: &Order) -> Self {
        match err {
            InsertionError::DuplicatedRecord => AddOrderError::DuplicatedOrder,
            InsertionError::DbError(err) => AddOrderError::Database(err.into()),
            InsertionError::AppDataMismatch(existing) => AddOrderError::AppDataMismatch {
                contract_app_data: order.data.app_data,
                // Unwrap because this error can only occur if full app data was
                // set.
                provided: order.metadata.full_app_data.clone().unwrap(),
                // Unwrap because we only store utf-8 full app data.
                existing: {
                    let s = String::from_utf8_lossy(&existing);
                    if let Cow::Owned(_) = s {
                        tracing::error!(uid=%order.metadata.uid, "app data is not utf-8")
                    }
                    s.into_owned()
                },
            },
            InsertionError::MetadataSerializationFailed(err) => {
                AddOrderError::MetadataSerializationFailed(err)
            }
        }
    }
}

// This requires a manual implementation because the `#[from]` attribute from
// `thiserror` implies `#[source]` which requires `ValidationError: Error`,
// which it currently does not!
impl From<ValidationError> for AddOrderError {
    fn from(err: ValidationError) -> Self {
        Self::OrderValidation(err)
    }
}

#[derive(Debug, Error)]
pub enum OrderCancellationError {
    #[error("invalid signature")]
    InvalidSignature,
    #[error("signer does not match order owner")]
    WrongOwner,
    #[error("order not found")]
    OrderNotFound,
    #[error("order already cancelled")]
    AlreadyCancelled,
    #[error("order fully executed")]
    OrderFullyExecuted,
    #[error("order expired")]
    OrderExpired,
    #[error("on-chain orders cannot be cancelled with off-chain signature")]
    OnChainOrder,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Error)]
pub enum OrderReplacementError {
    #[error("invalid signature")]
    InvalidSignature,
    #[error("signer does not match older order owner")]
    WrongOwner,
    #[error("old order is actively being bid on")]
    OldOrderActivelyBidOn,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug)]
pub struct QuoteMetadata {
    pub id: Option<QuoteId>,
    pub solver: Address,
}

impl From<&Quote> for QuoteMetadata {
    fn from(value: &Quote) -> Self {
        Self {
            id: value.id,
            solver: value.data.solver,
        }
    }
}

pub struct Orderbook {
    domain_separator: DomainSeparator,
    settlement_contract: Address,
    database: crate::database::Postgres,
    database_replica: crate::database::Postgres,
    order_validator: Arc<dyn OrderValidating>,
    app_data: Arc<crate::app_data::Registry>,
    active_order_competition_threshold: u32,
    order_simulator: SettlementSimulator,
}

impl Orderbook {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        domain_separator: DomainSeparator,
        settlement_contract: Address,
        database: crate::database::Postgres,
        database_replica: crate::database::Postgres,
        order_validator: Arc<dyn OrderValidating>,
        app_data: Arc<crate::app_data::Registry>,
        active_order_competition_threshold: u32,
        order_simulator: SettlementSimulator,
    ) -> Self {
        Metrics::initialize();
        Self {
            domain_separator,
            settlement_contract,
            database,
            database_replica,
            order_validator,
            app_data,
            active_order_competition_threshold,
            order_simulator,
        }
    }

    /// Validates and stores an order in the database.
    ///
    /// 1. If the provided app data is a hash (instead of a complete app data
    ///    JSON), retrieves it from the database.
    /// 3. Validates and constructs an order.
    /// 4. If the new order is to replace an old one, replaces it; otherwise,
    ///    the new order is simply inserted in the database
    #[instrument(skip_all)]
    pub async fn add_order(
        &self,
        payload: OrderCreation,
    ) -> Result<(OrderUid, Option<QuoteMetadata>), AddOrderError> {
        let full_app_data_override = match payload.app_data {
            OrderCreationAppData::Hash { hash } => self.app_data.find(&hash).await?,
            _ => None,
        };

        let replaced_order = self
            .get_replaced_order(&payload, full_app_data_override.as_deref())
            .await?;

        let (order, quote) = self
            .order_validator
            .validate_and_construct_order(
                payload,
                &self.domain_separator,
                self.settlement_contract,
                full_app_data_override,
            )
            .await?;

        let order_uid = order.metadata.uid;
        let quote_id = quote.as_ref().and_then(|q| q.id);

        // Check if it has to replace an existing order
        if let Some(old_order) = replaced_order {
            self.replace_order(order, old_order, quote_id).await?
        } else {
            self.database
                .insert_order(&order, quote_id)
                .await
                .map_err(|err| AddOrderError::from_insertion(err, &order))?;
            Metrics::on_order_operation(&order, OrderOperation::Created);
        }

        Ok((order_uid, quote.as_ref().map(QuoteMetadata::from)))
    }

    /// Finds an order for cancellation.
    ///
    /// Returns an error if the order cannot be found or cannot be cancelled
    /// (for example, orders using PreSign).
    async fn find_order_for_cancellation(
        &self,
        order_uid: &OrderUid,
    ) -> Result<Order, OrderCancellationError> {
        let order = self
            .database
            .single_order(order_uid)
            .await?
            .ok_or(OrderCancellationError::OrderNotFound)?;

        match order.metadata.status {
            OrderStatus::PresignaturePending => return Err(OrderCancellationError::OnChainOrder),
            OrderStatus::Open if !order.signature.scheme().is_ecdsa_scheme() => {
                return Err(OrderCancellationError::OnChainOrder);
            }
            OrderStatus::Fulfilled => return Err(OrderCancellationError::OrderFullyExecuted),
            OrderStatus::Cancelled => return Err(OrderCancellationError::AlreadyCancelled),
            OrderStatus::Expired => return Err(OrderCancellationError::OrderExpired),
            _ => {}
        }

        Ok(order)
    }

    pub async fn cancel_orders(
        &self,
        cancellation: SignedOrderCancellations,
    ) -> Result<(), OrderCancellationError> {
        let mut orders = Vec::new();
        for order_uid in &cancellation.data.order_uids {
            orders.push(self.find_order_for_cancellation(order_uid).await?);
        }

        // Verify the cancellation signer is the same as the order signers
        let signer = cancellation
            .validate(&self.domain_separator)
            .map_err(|_| OrderCancellationError::InvalidSignature)?;
        if orders.iter().any(|order| signer != order.metadata.owner) {
            return Err(OrderCancellationError::WrongOwner);
        };

        // orders are already known to exist in DB at this point, and signer is
        // known to be correct!
        self.database
            .cancel_orders(cancellation.data.order_uids, Utc::now())
            .await?;

        for order in &orders {
            tracing::debug!(order_uid =% order.metadata.uid, "order cancelled");
            Metrics::on_order_operation(order, OrderOperation::Cancelled);
        }

        Ok(())
    }

    pub async fn cancel_order(
        &self,
        cancellation: OrderCancellation,
    ) -> Result<(), OrderCancellationError> {
        let order = self
            .find_order_for_cancellation(&cancellation.order_uid)
            .await?;

        // Verify the cancellation signer is the same as the order signer.
        let signer = cancellation
            .validate(&self.domain_separator)
            .map_err(|_| OrderCancellationError::InvalidSignature)?;
        if signer != order.metadata.owner {
            return Err(OrderCancellationError::WrongOwner);
        };

        // order is already known to exist in DB at this point, and signer is
        // known to be correct!
        self.database
            .cancel_order(&order.metadata.uid, Utc::now())
            .await?;

        tracing::debug!(order_uid =% order.metadata.uid, "order cancelled");
        Metrics::on_order_operation(&order, OrderOperation::Cancelled);

        Ok(())
    }

    /// Using the provided app data, finds the order to be replaced.
    ///
    /// Validates the provided app data before searching for the order to be
    /// replaced.
    async fn get_replaced_order(
        &self,
        new_order: &OrderCreation,
        app_data_override: Option<&str>,
    ) -> Result<Option<Order>, AddOrderError> {
        let full_app_data = match &new_order.app_data {
            OrderCreationAppData::Hash { .. } => app_data_override,
            OrderCreationAppData::Both { full, .. } | OrderCreationAppData::Full { full } => {
                Some(full.as_str())
            }
        };

        if let Some(full_app_data) = full_app_data {
            let validated_app_data = Validator::new(usize::MAX)
                .validate(full_app_data.as_bytes())
                .map_err(AddOrderError::InvalidAppData)?;

            if let Some(replaced_order) = validated_app_data.protocol.replaced_order {
                return Ok(Some(
                    self.find_order_for_cancellation(&replaced_order.uid.into())
                        .await
                        .map_err(AddOrderError::OrderNotFound)?,
                ));
            }
        }
        Ok(None)
    }

    /// Replaces the `old_order` with `validated_new_order` in the database
    /// (cancels the old one and inserts the new one), but not before
    /// performing some validations.
    ///
    /// 1. New order's signature cannot be a `PreSign` order to avoid users
    ///    cancelling orders on someone else's behalf.
    /// 2. Old and new order MUST have the same signer.
    /// 3. The old order cannot be bid on (to prevent double spending).
    pub async fn replace_order(
        &self,
        validated_new_order: Order,
        old_order: Order,
        quote_id: Option<QuoteId>,
    ) -> Result<(), AddOrderError> {
        validated_new_order
            .signature
            .scheme()
            .try_to_ecdsa_scheme()
            .ok_or(AddOrderError::InvalidReplacement(
                OrderReplacementError::InvalidSignature,
            ))?;

        if validated_new_order.metadata.owner != old_order.metadata.owner {
            return Err(AddOrderError::InvalidReplacement(
                OrderReplacementError::WrongOwner,
            ));
        }

        if self
            .database
            .order_is_actively_bid_on(
                &old_order.metadata.uid,
                self.active_order_competition_threshold,
            )
            .await?
        {
            return Err(AddOrderError::InvalidReplacement(
                OrderReplacementError::OldOrderActivelyBidOn,
            ));
        }

        self.database
            .replace_order(&old_order.metadata.uid, &validated_new_order, quote_id)
            .await
            .map_err(|err| AddOrderError::from_insertion(err, &validated_new_order))?;
        Metrics::on_order_operation(&old_order, OrderOperation::Cancelled);
        Metrics::on_order_operation(&validated_new_order, OrderOperation::Created);

        Ok(())
    }

    pub async fn get_order(&self, uid: &OrderUid) -> Result<Option<Order>> {
        Ok(self
            .database_replica
            .single_order(uid)
            .await?
            .map(hide_quote_until_filled))
    }

    pub async fn get_orders(&self, uids: &[OrderUid]) -> Result<Vec<(OrderUid, Result<Order>)>> {
        Ok(self
            .database_replica
            .many_orders(uids)
            .await?
            .into_iter()
            .map(|(uid, order)| (uid, order.map(hide_quote_until_filled)))
            .collect())
    }

    pub async fn get_orders_for_tx(&self, hash: &B256) -> Result<Vec<Order>> {
        Ok(self
            .database_replica
            .orders_for_tx(hash)
            .await?
            .into_iter()
            .map(hide_quote_until_filled)
            .collect())
    }

    pub async fn get_auction(&self) -> Result<Option<dto::AuctionWithId>> {
        let auction = match self.database.most_recent_auction().await? {
            Some(auction) => auction,
            None => {
                tracing::warn!("there is no current auction");
                return Ok(None);
            }
        };
        Ok(Some(auction))
    }

    pub async fn get_user_orders(
        &self,
        owner: &Address,
        offset: u64,
        limit: u64,
    ) -> Result<Vec<Order>> {
        Ok(self
            .database_replica
            .user_orders(owner, offset, Some(limit))
            .await
            .context("get_user_orders error")?
            .into_iter()
            .map(hide_quote_until_filled)
            .collect())
    }

    pub async fn get_order_status(
        &self,
        uid: &OrderUid,
    ) -> Result<dto::order::Status, OrderStatusError> {
        let solutions = |response: model::solver_competition_v2::Response| {
            response
                .solutions
                .into_iter()
                .map(|solution| {
                    let executed_amounts = solution.orders.iter().find_map(|order| {
                        (order.id == *uid).then_some(dto::order::ExecutedAmounts {
                            sell: order.sell_amount,
                            buy: order.buy_amount,
                        })
                    });
                    dto::order::SolutionInclusion {
                        solver: solution.solver_address,
                        executed_amounts,
                    }
                })
                .collect::<Vec<_>>()
        };

        let latest_competition = async {
            let competition = self
                .database
                .load_latest_competition(None)
                .await
                .map_err(Into::<OrderStatusError>::into)?;
            Ok::<_, OrderStatusError>(solutions(competition))
        };

        // Once an order was executed we always want to return `Traded` with the
        // competition data of its latest trade, not of the latest auction.
        // Under some circumstances it can happen that the latest state of an
        // already executed order is not `Traded`. To detect that we first check
        // the trades table and return the appropriate competition data.
        match self.database.latest_trade_tx_hash(uid).await? {
            Some(Some(tx_hash)) => {
                let competition = self
                    .database
                    .load_competition_by_tx_hash(tx_hash, None)
                    .await?;
                return Ok(dto::order::Status::Traded(solutions(competition)));
            }
            // order executed but not fully indexed and processed
            Some(None) => {
                return Ok(dto::order::Status::Traded(latest_competition.await?));
            }
            None => (),
        }

        let latest_event = self.database.latest_order_event(uid).await?;
        let status = match latest_event.ok_or(OrderStatusError::NotFound)?.label {
            OrderEventLabel::Ready => dto::order::Status::Active,
            OrderEventLabel::Created => dto::order::Status::Scheduled,
            OrderEventLabel::Considered => dto::order::Status::Solved(latest_competition.await?),
            OrderEventLabel::Executing => dto::order::Status::Executing(latest_competition.await?),
            // order executed but not fully indexed and processed
            OrderEventLabel::Traded => dto::order::Status::Traded(latest_competition.await?),
            OrderEventLabel::Cancelled => dto::order::Status::Cancelled,
            OrderEventLabel::Filtered => dto::order::Status::Open,
            OrderEventLabel::Invalid => dto::order::Status::Open,
        };
        Ok(status)
    }

    /// Simulates an order based on its Uid using the OrderSimulator.
    ///
    /// The returned value contains the simulation result and tenderly API
    /// request object that can be used to debug it.
    pub async fn simulate_order(
        &self,
        uid: &OrderUid,
        block_number: Option<u64>,
    ) -> Result<Option<OrderSimulationResult>, OrderSimulationError> {
        let Some(order) = self
            .get_order(uid)
            .await
            .map_err(OrderSimulationError::Other)?
        else {
            return Ok(None);
        };

        let full_app_data = order.metadata.full_app_data.clone().ok_or_else(|| {
            OrderSimulationError::Other(anyhow!(
                "can't find the full app data for this order in the database, can't simulate the \
                 order correctly without that"
            ))
        })?;

        let sim = self
            .order_simulator
            .new_simulation_builder()
            .with_orders([simulation_builder::Order::new(order.data)
                .with_signature(order.metadata.owner, order.signature)
                .fill_at(
                    simulation_builder::ExecutionAmount::Remaining,
                    simulation_builder::PriceEncoding::LimitPrice,
                )])
            .parameters_from_app_data(&full_app_data)
            .map_err(|err| {
                OrderSimulationError::MalformedInput(anyhow!("app_data `{}`: {err}", full_app_data))
            })?
            .at_block(
                block_number
                    .map(simulation_builder::Block::Number)
                    .unwrap_or(simulation_builder::Block::Latest),
            )
            .provide_sufficient_buy_tokens()
            .from_solver(simulation_builder::Solver::Fake(None))
            .with_access_lists(simulation_builder::AccessLists::Full)
            .build()
            .await
            .context("failed to finalize simulation")
            .map_err(OrderSimulationError::Other)?;

        let simulation_result = sim
            .simulate_with_tenderly_report()
            .await
            .context("failed to execute simulation")
            .map_err(OrderSimulationError::Other)?;

        Ok(Some(OrderSimulationResult {
            tenderly_url: simulation_result.tenderly_url,
            tenderly_request: simulation_result.tenderly_request,
            error: simulation_result.error,
        }))
    }

    /// Simulates an arbitrary order without requiring it to exist in the
    /// database.
    pub async fn simulate_custom_order(
        &self,
        request: OrderSimulationRequest,
    ) -> Result<OrderSimulationResult, OrderSimulationError> {
        let app_data_hash = keccak256(&request.app_data);

        let sim = self
            .order_simulator
            .new_simulation_builder()
            .with_orders([simulation_builder::Order::new(OrderData {
                sell_token: request.sell_token,
                buy_token: request.buy_token,
                sell_amount: request.sell_amount.into(),
                buy_amount: request.buy_amount,
                kind: request.kind,
                receiver: request.receiver,
                sell_token_balance: request.sell_token_balance,
                buy_token_balance: request.buy_token_balance,
                fee_amount: request.fee_amount,
                valid_to: request.valid_to,
                app_data: AppDataHash(app_data_hash.into()),
                partially_fillable: request.partially_fillable,
            })
            .with_signature(request.owner, request.signature)
            .fill_at(
                simulation_builder::ExecutionAmount::Full,
                simulation_builder::PriceEncoding::LimitPrice,
            )])
            .parameters_from_app_data(&request.app_data)
            .map_err(|err| {
                OrderSimulationError::MalformedInput(anyhow!(
                    "app_data `{}`: {err}",
                    request.app_data
                ))
            })?
            .at_block(
                request
                    .block_number
                    .map(simulation_builder::Block::Number)
                    .unwrap_or(simulation_builder::Block::Latest),
            )
            .provide_sufficient_buy_tokens()
            .from_solver(simulation_builder::Solver::Fake(None))
            .with_access_lists(simulation_builder::AccessLists::Full)
            .build()
            .await
            .context("failed to finalize simulation")
            .map_err(OrderSimulationError::Other)?;

        let simulation_result = sim
            .simulate_with_tenderly_report()
            .await
            .context("failed to execute simulation")
            .map_err(OrderSimulationError::Other)?;

        Ok(OrderSimulationResult {
            tenderly_url: simulation_result.tenderly_url,
            tenderly_request: simulation_result.tenderly_request,
            error: simulation_result.error,
        })
    }
}

#[derive(Error, Debug)]
pub enum OrderStatusError {
    #[error("order status not found")]
    NotFound,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<LoadSolverCompetitionError> for OrderStatusError {
    fn from(value: LoadSolverCompetitionError) -> Self {
        match value {
            LoadSolverCompetitionError::NotFound => Self::NotFound,
            LoadSolverCompetitionError::Other(err) => Self::Other(err),
        }
    }
}

#[derive(Error, Debug)]
pub enum OrderSimulationError {
    #[error("malformed input")]
    MalformedInput(anyhow::Error),
    #[error("simulation could not be created for order")]
    Other(anyhow::Error),
}

#[async_trait::async_trait]
impl LivenessChecking for Orderbook {
    /// Answering at all proves the runtime is responsive, which is all a
    /// restart can fix.
    async fn is_alive(&self) -> bool {
        true
    }
}

/// Only reveals the quote of orders that have been at least partially filled.
/// That is enough for solvers to audit quote rewards but prevents them from
/// placing and cancelling orders just to study other solvers' quotes.
/// Apply this to every order returned via the API, even if the underlying
/// query currently doesn't load the quote.
fn hide_quote_until_filled(mut order: Order) -> Order {
    if order.metadata.executed_buy_amount == BigUint::ZERO
        && order.metadata.executed_sell_amount == BigUint::ZERO
    {
        order.metadata.quote = None;
    }
    order
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::database::orders::MockOrderStoring,
        mockall::predicate::eq,
        model::{
            order::{OrderData, OrderMetadata, OrderQuote},
            signature::Signature,
        },
        shared::order_validation::MockOrderValidating,
    };

    /// Simulator for tests that don't simulate. Its provider only answers the
    /// calls `SettlementSimulator::new` makes.
    async fn unused_simulator() -> SettlementSimulator {
        use alloy::{
            primitives::U64,
            providers::{Provider, ProviderBuilder, mock::Asserter},
        };

        let asserter = Asserter::new();
        // authenticator, vault relayer, domain separator and chain id
        asserter.push_success(&B256::ZERO);
        asserter.push_success(&B256::ZERO);
        asserter.push_success(&B256::ZERO);
        asserter.push_success(&U64::from(1));
        let provider = ProviderBuilder::new()
            .connect_mocked_client(asserter)
            .erased();
        SettlementSimulator::new(
            contracts::GPv2Settlement::Instance::new(Address::ZERO, provider),
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            u64::MAX,
            Arc::new(balance_overrides::DummyStateOverrider),
            ethrpc::block_stream::mock_single_block(Default::default()),
            None,
            None,
        )
        .await
        .unwrap()
    }

    #[test]
    fn quote_only_revealed_after_fill() {
        let quote = OrderQuote {
            metadata: serde_json::json!({ "interactions": [] }),
            ..Default::default()
        };
        let order = Order {
            metadata: OrderMetadata {
                quote: Some(quote.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(hide_quote_until_filled(order.clone()).metadata.quote, None);

        // Either side being executed is enough to reveal the quote.
        let mut only_buy_executed = order.clone();
        only_buy_executed.metadata.executed_buy_amount = BigUint::from(1u8);
        let only_buy_executed = hide_quote_until_filled(only_buy_executed);
        assert_eq!(only_buy_executed.metadata.quote, Some(quote.clone()));

        let mut partially_filled = order;
        partially_filled.metadata.executed_sell_amount = BigUint::from(1u8);
        let partially_filled = hide_quote_until_filled(partially_filled);
        assert_eq!(partially_filled.metadata.quote, Some(quote));

        // The quote's execution plan must never be exposed via the API.
        let json = serde_json::to_value(&partially_filled).unwrap();
        assert!(!json["quote"].as_object().unwrap().contains_key("metadata"));
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_replace_order_verifies_signer_and_app_data() {
        let old_order = Order {
            metadata: OrderMetadata {
                uid: OrderUid([1; 56]),
                owner: Address::new([1; 20]),
                ..Default::default()
            },
            data: OrderData {
                valid_to: u32::MAX,
                ..Default::default()
            },
            ..Default::default()
        };
        let new_order_uid = OrderUid([2; 56]);

        let mut database = MockOrderStoring::new();
        database
            .expect_single_order()
            .with(eq(old_order.metadata.uid))
            .returning({
                let old_order = old_order.clone();
                move |_| Ok(Some(old_order.clone()))
            });
        database.expect_replace_order().returning(|_, _, _| Ok(()));

        let mut order_validator = MockOrderValidating::new();
        order_validator
            .expect_validate_and_construct_order()
            .returning(move |creation, _, _, _| {
                Ok((
                    Order {
                        metadata: OrderMetadata {
                            owner: creation.from.unwrap(),
                            uid: new_order_uid,
                            ..Default::default()
                        },
                        data: creation.data(),
                        signature: creation.signature,
                        ..Default::default()
                    },
                    Default::default(),
                ))
            });

        let database =
            crate::database::Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&database.pool).await.unwrap();
        database.insert_order(&old_order, None).await.unwrap();

        let database_replica = database.clone();
        let app_data = Arc::new(crate::app_data::Registry::new(
            Validator::new(8192),
            database.clone(),
            None,
            1024,
        ));
        let orderbook = Orderbook {
            database,
            database_replica,
            order_validator: Arc::new(order_validator),
            domain_separator: Default::default(),
            settlement_contract: Address::repeat_byte(0xba),
            app_data,
            active_order_competition_threshold: Default::default(),
            order_simulator: unused_simulator().await,
        };

        // Different owner
        assert!(matches!(
            orderbook
                .add_order(OrderCreation {
                    from: Some(Address::repeat_byte(2)),
                    signature: Signature::Eip712(Default::default()),
                    app_data: OrderCreationAppData::Full {
                        full: format!(
                            r#"{{"version":"1.1.0","metadata":{{"replacedOrder":{{"uid":"{}"}}}}}}"#,
                            old_order.metadata.uid
                        )
                    },
                    ..Default::default()
                },)
                .await,
            Err(AddOrderError::InvalidReplacement(
                OrderReplacementError::WrongOwner
            ))
        ));

        // Different replacedOrder
        assert!(matches!(
            orderbook
                .add_order(OrderCreation {
                    from: Some(Address::repeat_byte(2)),
                    signature: Signature::Eip712(Default::default()),
                    app_data: OrderCreationAppData::Full {
                        full: format!(
                            r#"{{"version":"1.1.0","metadata":{{"replacedOrder":{{"uid":"{}"}}}}}}"#,
                            OrderUid::from_integer(1000),
                        )
                    },
                    ..Default::default()
                },)
                .await,
            Err(AddOrderError::OrderNotFound(
                OrderCancellationError::OrderNotFound
            ))
        ));

        // Non-signed order.
        assert!(matches!(
            orderbook
                .add_order(OrderCreation {
                    from: Some(old_order.metadata.owner),
                    signature: Signature::PreSign,
                    app_data: OrderCreationAppData::Full {
                        full: format!(
                            r#"{{"version":"1.1.0","metadata":{{"replacedOrder":{{"uid":"{}"}}}}}}"#,
                            old_order.metadata.uid
                        )
                    },
                    ..Default::default()
                },)
                .await,
            Err(AddOrderError::InvalidReplacement(
                OrderReplacementError::InvalidSignature
            ))
        ));

        // Stars align...
        let (order_id, _) = orderbook
            .add_order(OrderCreation {
                from: Some(old_order.metadata.owner),
                signature: Signature::Eip712(Default::default()),
                app_data: OrderCreationAppData::Full {
                    full: format!(
                        r#"{{"version":"1.1.0","metadata":{{"replacedOrder":{{"uid":"{}"}}}}}}"#,
                        old_order.metadata.uid
                    ),
                },
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(order_id, new_order_uid,);
    }
}
