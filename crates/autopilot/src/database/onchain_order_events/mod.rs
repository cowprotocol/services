pub mod ethflow_events;
pub mod event_retriever;

use {
    super::{Metrics as DatabaseMetrics, Postgres, events::bytes_to_order_uid},
    crate::database::events::log_to_event_index,
    alloy::{
        eips::BlockNumberOrTag,
        primitives::{Address, TxHash, U256},
        rpc::types::Log,
    },
    anyhow::{Context, Result, anyhow, bail},
    app_data::{AppDataHash, ExecutionMode, ProtocolAppData},
    chrono::{TimeZone, Utc},
    contracts::{
        CoWSwapOnchainOrders::CoWSwapOnchainOrders::{
            CoWSwapOnchainOrdersEvents as ContractEvent,
            OrderInvalidation,
            OrderPlacement as ContractOrderPlacement,
        },
        GPv2AllowListAuthentication,
        HooksTrampoline::{self, HooksTrampoline::Hook},
    },
    database::{
        PgTransaction,
        byte_array::ByteArray,
        events::EventIndex,
        onchain_broadcasted_orders::{OnchainOrderPlacement, OnchainOrderPlacementError},
        orders::{Order, insert_quotes},
    },
    eth_domain_types::Receiver,
    ethrpc::{AlloyProvider, Web3, block_stream::timestamp_of_block_in_seconds},
    event_indexing::{block_retriever::RangeInclusive, event_handler::EventStoring},
    futures::{StreamExt, future, stream},
    itertools::{izip, multiunzip},
    model::{
        DomainSeparator,
        order::{
            BuyTokenDestination,
            OrderData,
            OrderKind,
            OrderUid,
            QuoteAmounts,
            SellTokenSource,
        },
        signature::SigningScheme,
    },
    number::conversions::u256_to_big_decimal,
    observe::tracing::distributed::request_id,
    shared::{
        db_order_conversions::{
            buy_token_destination_into,
            order_kind_into,
            sell_token_source_into,
            signing_scheme_into,
        },
        order_quoting::{OrderQuoting, Quote, QuoteSearchParameters},
        order_validation::{
            ValidationError,
            convert_signing_scheme_into_quote_signing_scheme,
            get_or_create_quote,
        },
    },
    sqlx::PgConnection,
    std::{
        collections::{HashMap, HashSet},
        sync::Arc,
    },
    tracing::Instrument,
};

pub struct OnchainOrderParser<EventData: Send + Sync, EventRow: Send + Sync> {
    db: Postgres,
    web3: Web3,
    quoter: Arc<dyn OrderQuoting>,
    custom_onchain_data_parser: Box<dyn OnchainOrderParsing<EventData, EventRow>>,
    domain_separator: DomainSeparator,
    settlement_contract: Address,
    metrics: &'static Metrics,
    trampoline: HooksTrampoline::Instance,
    wrapper_validator: order_validation::wrappers::Validator,
}

impl<EventData, EventRow> OnchainOrderParser<EventData, EventRow>
where
    EventData: Send + Sync,
    EventRow: Send + Sync,
{
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        db: Postgres,
        web3: Web3,
        quoter: Arc<dyn OrderQuoting>,
        custom_onchain_data_parser: Box<dyn OnchainOrderParsing<EventData, EventRow>>,
        domain_separator: DomainSeparator,
        settlement_contract: Address,
        trampoline: HooksTrampoline::Instance,
        authenticator: GPv2AllowListAuthentication::Instance,
    ) -> Self {
        OnchainOrderParser {
            db,
            web3,
            quoter,
            custom_onchain_data_parser,
            domain_separator,
            settlement_contract,
            metrics: Metrics::get(),
            trampoline,
            wrapper_validator: order_validation::wrappers::Validator::new(
                authenticator,
                settlement_contract,
            ),
        }
    }
}

// The following struct describes the return type from the custom order parsing
// logic. All parser must return a quote_id, as this is currently required by
// the protocol.
pub struct OnchainOrderCustomData<T> {
    quote_id: i64,
    additional_data: Option<T>,
}

// The following trait allows to implement custom onchain order parsing for
// differently placed orders. E.g., there will be a implementation for ethflow
// and presign orders. For each of the customs types, the trait allows to
// implement parsing the on-chain data and storing the event data

// The generic EventData stores the result of the custom event parsing
// The generic EvenDataForDB contains the prepared data that will be appended
// to the database
#[cfg_attr(test, mockall::automock)]
#[async_trait::async_trait]
pub trait OnchainOrderParsing<EventData, EventRow>: Send + Sync
where
    EventData: Send + Sync + Clone,
    EventRow: Send + Sync,
{
    // This function allows each implementaiton to store custom data to the
    // database
    async fn append_custom_order_info_to_db<'a>(
        &self,
        ex: &mut PgTransaction<'a>,
        custom_onchain_data: Vec<EventRow>,
    ) -> Result<()>;

    // This function allows to parse each event contract differently

    // The implementaiton is expected to not error on normal parsing errors
    // Events for which a regular parsing error happens should just be dropped
    // Errors that are unexpected / non-recoverable should be returned as errors
    fn parse_custom_event_data(
        &self,
        contract_events: &[(ContractEvent, Log)],
    ) -> Result<Vec<(EventIndex, OnchainOrderCustomData<EventData>)>>;

    // This function allow to create the specific object that will be stored in
    // the database by the fn append_custo_order_info_to_db
    fn customized_event_data_for_event_index(
        &self,
        event_index: &EventIndex,
        order: &Order,
        hashmap: &HashMap<EventIndex, EventData>,
        onchain_order_placement: &OnchainOrderPlacement,
    ) -> EventRow;
}

/// This name is used to store the latest indexed block in the db.
pub(crate) const INDEX_NAME: &str = "onchain_orders";

#[async_trait::async_trait]
impl<T, W> EventStoring<(ContractEvent, Log)> for OnchainOrderParser<T, W>
where
    T: Send + Sync + Clone,
    W: Send + Sync + Clone,
{
    async fn last_event_block(&self) -> Result<u64> {
        let _timer = DatabaseMetrics::get()
            .database_queries
            .with_label_values(&["read_last_block_onchain_orders"])
            .start_timer();
        crate::boundary::events::read_last_block_from_db(&self.db.pool, INDEX_NAME).await
    }

    async fn persist_last_indexed_block(&mut self, latest_block: u64) -> Result<()> {
        let _timer = DatabaseMetrics::get()
            .database_queries
            .with_label_values(&["update_last_block_onchain_orders"])
            .start_timer();
        crate::boundary::events::write_last_block_to_db(&self.db.pool, latest_block, INDEX_NAME)
            .await
    }

    async fn replace_events(
        &mut self,
        events: Vec<(ContractEvent, Log)>,
        range: RangeInclusive<u64>,
    ) -> Result<()> {
        let _timer = DatabaseMetrics::get()
            .database_queries
            .with_label_values(&["replace_onchain_order_events"])
            .start_timer();

        let mut transaction = self.db.pool.begin().await?;

        self.delete_events(&mut transaction, range).await?;
        self.insert_events(events, &mut transaction).await?;

        transaction.commit().await.context("commit")?;

        Ok(())
    }

    async fn append_events(&mut self, events: Vec<(ContractEvent, Log)>) -> Result<()> {
        let _timer = DatabaseMetrics::get()
            .database_queries
            .with_label_values(&["append_onchain_order_events"])
            .start_timer();

        let mut transaction = self.db.pool.begin().await?;
        self.insert_events(events, &mut transaction).await?;
        transaction.commit().await.context("commit")?;

        Ok(())
    }
}

impl<T: Send + Sync + Clone, W: Send + Sync> OnchainOrderParser<T, W> {
    async fn extract_custom_and_general_order_data(
        &self,
        order_placement_events: Vec<(ContractEvent, Log)>,
    ) -> Result<(
        Vec<W>,
        Vec<Option<database::orders::Quote>>,
        Vec<(database::events::EventIndex, OnchainOrderPlacement)>,
        Vec<Order>,
        Vec<TxHash>,
    )> {
        let block_number_timestamp_hashmap =
            get_block_numbers_of_events(&self.web3.provider, &order_placement_events).await?;
        let custom_event_data = self
            .custom_onchain_data_parser
            .parse_custom_event_data(&order_placement_events)?;
        let mut custom_data_hashmap = HashMap::new();
        let mut quote_id_hashmap = HashMap::new();
        for (event_index, custom_onchain_data) in custom_event_data.iter() {
            if let Some(additional_data) = &custom_onchain_data.additional_data {
                custom_data_hashmap.insert(*event_index, additional_data.clone());
            }
            quote_id_hashmap.insert(*event_index, custom_onchain_data.quote_id);
        }
        let events_and_quotes = order_placement_events
            .into_iter()
            .filter_map(|(event, log)| {
                let tx_hash = log.transaction_hash?;
                let event_index = log_to_event_index(&log)?;
                let quote_id = quote_id_hashmap.get(&event_index)?;

                Some((
                    event,
                    log,
                    // timestamp must be available, as otherwise, the
                    // function get_block_numbers_of_events would have errored
                    *block_number_timestamp_hashmap
                        .get(&(event_index.block_number as u64))
                        .unwrap() as i64,
                    *quote_id,
                    tx_hash,
                ))
            });
        let onchain_order_data = parse_general_onchain_order_placement_data(
            &*self.quoter,
            events_and_quotes,
            self.domain_separator,
            self.settlement_contract,
            self.metrics,
        )
        .await;

        let data_tuple = onchain_order_data.into_iter().map(
            |(event_index, quote, onchain_order_placement, order, tx_hash)| {
                (
                    self.custom_onchain_data_parser
                        .customized_event_data_for_event_index(
                            &event_index,
                            &order,
                            &custom_data_hashmap,
                            &onchain_order_placement,
                        ),
                    quote,
                    (event_index, onchain_order_placement),
                    order,
                    tx_hash,
                )
            },
        );
        Ok(multiunzip(data_tuple))
    }

    async fn delete_events(
        &self,
        transaction: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        range: RangeInclusive<u64>,
    ) -> Result<()> {
        database::onchain_broadcasted_orders::mark_as_reorged(
            transaction,
            i64::try_from(*range.start()).unwrap_or(i64::MAX),
        )
        .await
        .context("mark_onchain_order_events failed")?;

        database::onchain_invalidations::delete_invalidations(
            transaction,
            i64::try_from(*range.start()).unwrap_or(i64::MAX),
        )
        .await
        .context("invalidating_onchain_order_events failed")?;

        Ok(())
    }

    async fn insert_events(
        &self,
        events: Vec<(ContractEvent, Log)>,
        transaction: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    ) -> Result<()> {
        let order_placement_events = events
            .clone()
            .into_iter()
            .filter(|(event, _)| matches!(event, ContractEvent::OrderPlacement(_)))
            .collect();
        let invalidation_events = get_invalidation_events(events)?;
        let invalided_order_uids = extract_invalidated_order_uids(invalidation_events)?;
        let (custom_onchain_data, quotes, broadcasted_order_data, mut orders, tx_hashes) = self
            .extract_custom_and_general_order_data(order_placement_events)
            .await?;

        database::onchain_invalidations::insert_onchain_invalidations(
            transaction,
            invalided_order_uids.as_slice(),
        )
        .await
        .context("insert_onchain_invalidations failed")?;

        self.custom_onchain_data_parser
            .append_custom_order_info_to_db(transaction, custom_onchain_data)
            .await
            .context("append_custom_onchain_orders failed")?;

        database::onchain_broadcasted_orders::append(
            transaction,
            broadcasted_order_data.as_slice(),
        )
        .await
        .context("append_onchain_orders failed")?;

        // We only need to insert quotes for orders that will be included in an
        // auction (they are needed to compute solver rewards). If placement
        // failed, then the quote is not needed.
        insert_quotes(
            transaction,
            quotes
                .clone()
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .as_slice(),
        )
        .await
        .context("appending quotes for onchain orders failed")?;

        handle_app_data(
            transaction,
            &mut orders,
            &self.trampoline,
            &self.wrapper_validator,
        )
        .await
        .context("failed to handle app data")?;

        database::orders::insert_orders_and_ignore_conflicts(transaction, orders.as_slice())
            .await
            .context("insert_orders failed")?;

        for order in &invalided_order_uids {
            tracing::debug!(?order, "invalidated order");
        }
        for (order, quote, tx_hash) in izip!(orders, quotes, tx_hashes) {
            tracing::debug!(order =? order.uid, ?quote, onchain_transaction_hash = ?tx_hash, "order created");
        }

        Ok(())
    }
}

/// Returns the timestamp of every block that emitted one of the events.
///
/// Logs usually carry their block's timestamp already, but the field is
/// optional in the JSON-RPC spec and not every node returns it. Only blocks
/// whose timestamp is missing get fetched.
#[tracing::instrument(skip_all)]
async fn get_block_numbers_of_events(
    provider: &AlloyProvider,
    events: &[(ContractEvent, Log)],
) -> Result<HashMap<u64, u32>> {
    let mut timestamps = HashMap::new();
    let mut missing_timestamps = HashSet::new();
    for (_, log) in events {
        let block_number = log
            .block_number
            .ok_or_else(|| anyhow!("event without metadata"))?;
        let Some(timestamp) = log.block_timestamp else {
            missing_timestamps.insert(block_number);
            continue;
        };
        let timestamp = u32::try_from(timestamp)
            .with_context(|| format!("block {block_number} timestamp is not u32"))?;
        timestamps.insert(block_number, timestamp);
    }
    missing_timestamps.retain(|block_number| !timestamps.contains_key(block_number));
    if missing_timestamps.is_empty() {
        return Ok(timestamps);
    }

    tracing::debug!(blocks = ?missing_timestamps, "logs are missing block timestamps");
    let futures = missing_timestamps
        .into_iter()
        .map(|block_number| async move {
            let timestamp =
                timestamp_of_block_in_seconds(provider, BlockNumberOrTag::Number(block_number))
                    .await?;
            anyhow::Ok((block_number, timestamp))
        });
    timestamps.extend(future::try_join_all(futures).await?);
    Ok(timestamps)
}

fn get_invalidation_events(
    events: Vec<(ContractEvent, Log)>,
) -> Result<Vec<(EventIndex, OrderInvalidation)>> {
    events
        .into_iter()
        .filter_map(|(data, log)| {
            let Some(event_index) = log_to_event_index(&log) else {
                return Some(Err(anyhow!("invalidation event without metadata")));
            };
            let data = match data {
                ContractEvent::OrderInvalidation(event) => event,
                _ => {
                    return None;
                }
            };
            Some(Ok((event_index, data)))
        })
        .collect()
}

fn extract_invalidated_order_uids(
    invalidations: Vec<(EventIndex, OrderInvalidation)>,
) -> Result<Vec<(EventIndex, database::OrderUid)>> {
    invalidations
        .into_iter()
        .map(|(event_index, invalidation)| {
            Ok((
                event_index,
                // The following conversion should not error, as the contract
                // enforces that the enough bytes are sent
                // If the error happens anyways, we want to stop indexing and
                // hence escalate the error
                bytes_to_order_uid(&invalidation.orderUid)?,
            ))
        })
        .collect()
}

type GeneralOnchainOrderPlacementData = (
    EventIndex,
    Option<database::orders::Quote>,
    OnchainOrderPlacement,
    Order,
    TxHash,
);
async fn parse_general_onchain_order_placement_data<I>(
    quoter: &'_ dyn OrderQuoting,
    order_placement_events_and_quotes_zipped: I,
    domain_separator: DomainSeparator,
    settlement_contract: Address,
    metrics: &'static Metrics,
) -> Vec<GeneralOnchainOrderPlacementData>
where
    I: Iterator<Item = (ContractEvent, Log, i64, i64, TxHash)>,
{
    let futures = order_placement_events_and_quotes_zipped.map(
        |(data, log, event_timestamp, quote_id, tx_hash)| async move {
            let Some(event_index) = log_to_event_index(&log) else {
                metrics.inc_onchain_order_errors("no_metadata");
                return Err(anyhow!("event without metadata"));
            };
            let event = match data {
                ContractEvent::OrderPlacement(event) => event,
                _ => {
                    unreachable!(
                        "Should not try to parse orders from events other than OrderPlacement"
                    )
                }
            };
            let detailed_order_data =
                extract_order_data_from_onchain_order_placement_event(&event, domain_separator);
            if detailed_order_data.is_err() {
                metrics.inc_onchain_order_errors("bad_parsing");
            }
            let (order_data, owner, signing_scheme, order_uid) = detailed_order_data?;

            // Orders that sign a fee upfront (the former market orders) are no
            // longer supported, so don't bother quoting them.
            let quote_result = if order_data.fee_amount.is_zero() {
                // Its own request id, so the quote events and the driver
                // logs of one order can be matched. The order uid is on each
                // log too, so the id can be found from the order.
                let span = tracing::info_span!(
                    request_id::SPAN_NAME,
                    { request_id::REQUEST_ID.span_field } = request_id::generate(),
                    %order_uid,
                );
                get_quote(quoter, order_data, signing_scheme, &quote_id)
                    .instrument(span)
                    .await
            } else {
                Err(OnchainOrderPlacementError::NonZeroFee)
            };
            let order_data = convert_onchain_order_placement(
                &event,
                event_timestamp,
                quote_result.clone(),
                order_data,
                signing_scheme,
                order_uid,
                owner,
                settlement_contract,
                metrics,
            );
            let quote = match quote_result {
                Ok(quote) => Some(database::orders::Quote {
                    order_uid: order_data.1.uid,
                    gas_amount: quote.data.fee_parameters.gas_amount,
                    gas_price: quote.data.fee_parameters.gas_price,
                    sell_token_price: quote.data.fee_parameters.sell_token_price,
                    sell_amount: u256_to_big_decimal(&quote.sell_amount),
                    buy_amount: u256_to_big_decimal(&quote.buy_amount),
                    solver: ByteArray(*quote.data.solver.0),
                    verified: quote.data.verified,
                    metadata: quote.data.metadata.clone().try_into()?,
                    quote_id: Some(quote_id),
                }),
                Err(err) => {
                    let err_label = err.to_metrics_label();
                    tracing::debug!(
                        "Could not retrieve a quote for order {:?}: {err_label}",
                        order_data.1.uid,
                    );
                    metrics.inc_onchain_order_errors(err_label);
                    None
                }
            };
            Ok((event_index, quote, order_data.0, order_data.1, tx_hash))
        },
    );
    let onchain_order_placement_data: Vec<Result<GeneralOnchainOrderPlacementData>> =
        stream::iter(futures).buffer_unordered(10).collect().await;
    onchain_order_placement_data
        .into_iter()
        .filter_map(|data| match data {
            Err(err) => {
                tracing::debug!("Error while parsing onchain orders: {err:?}");
                None
            }
            Ok(data) => Some(data),
        })
        .collect()
}

async fn get_quote(
    quoter: &dyn OrderQuoting,
    order_data: OrderData,
    signing_scheme: SigningScheme,
    quote_id: &i64,
) -> Result<Quote, OnchainOrderPlacementError> {
    let quote_signing_scheme = convert_signing_scheme_into_quote_signing_scheme(
        signing_scheme,
        false,
        // Currently, only ethflow orders are indexed with this onchain
        // parser. For ethflow orders, we are okay to subsidize the
        // orders and allow them to set the verification limit to 0.
        // For general orders, this could result in a too big subsidy.
        0u64,
    )
    .map_err(|_| OnchainOrderPlacementError::Other)?;

    let parameters = QuoteSearchParameters {
        sell_token: order_data.sell_token,
        buy_token: order_data.buy_token,
        sell_amount: order_data.sell_amount,
        buy_amount: order_data.buy_amount,
        fee_amount: order_data.fee_amount,
        kind: order_data.kind,
        signing_scheme: quote_signing_scheme,
        hook_gas: 0,
        // Verified quotes always have prices that are at most as good as
        // unverified quotes but can be lower.
        // If the best quote we can find or compute on the fly for this order
        // suggests a worse price than the order was created with it will cause
        // a `QuoteNotFound` or other error. Orders indexed with errors are not
        // eligible for automatic refunding. Because we want to be generous with
        // refunding EthFlow orders we therefore don't request a verified quote
        // here on purpose.
        verification: Default::default(),
        fast_path: false,
    };

    get_or_create_quote(quoter, &parameters, Some(*quote_id))
        .await
        .map_err(|err| match err {
            ValidationError::Partial(_) => OnchainOrderPlacementError::PreValidationError,
            _ => OnchainOrderPlacementError::Other,
        })
}

#[expect(clippy::too_many_arguments)]
fn convert_onchain_order_placement(
    order_placement: &ContractOrderPlacement,
    event_timestamp: i64,
    quote: Result<Quote, OnchainOrderPlacementError>,
    order_data: OrderData,
    signing_scheme: SigningScheme,
    order_uid: OrderUid,
    owner: Address,
    settlement_contract: Address,
    metrics: &'static Metrics,
) -> (OnchainOrderPlacement, Order) {
    // eth flow orders are expected to be within the market price so they are
    // executed fast (we don't want to reserve the user's ETH for too long)
    if quote.as_ref().is_ok_and(|quote| {
        !order_data.within_market(QuoteAmounts {
            sell: quote.sell_amount,
            buy: quote.buy_amount,
            fee: quote.fee_amount,
        })
    }) {
        tracing::debug!(%order_uid, ?owner, "order is outside market price");
        metrics.inc_onchain_order_errors("outside_market_price");
    }

    let order = database::orders::Order {
        uid: ByteArray(order_uid.0),
        owner: ByteArray(owner.0.0),
        creation_timestamp: Utc.timestamp_opt(event_timestamp, 0).unwrap(),
        sell_token: ByteArray(order_data.sell_token.0.0),
        buy_token: ByteArray(order_data.buy_token.0.0),
        receiver: ByteArray(*order_data.receiver.raw_bytes()),
        sell_amount: u256_to_big_decimal(&order_data.sell_amount),
        buy_amount: u256_to_big_decimal(&order_data.buy_amount),
        valid_to: order_data.valid_to as i64,
        app_data: ByteArray(order_data.app_data.0),
        fee_amount: u256_to_big_decimal(&order_data.fee_amount),
        kind: order_kind_into(order_data.kind),
        partially_fillable: order_data.partially_fillable,
        signature: order_placement.signature.data.to_vec(),
        signing_scheme: signing_scheme_into(signing_scheme),
        settlement_contract: ByteArray(settlement_contract.0.0),
        sell_token_balance: sell_token_source_into(order_data.sell_token_balance),
        buy_token_balance: buy_token_destination_into(order_data.buy_token_balance),
        cancellation_timestamp: None,
        // Backfilled from the order's app-data in `handle_app_data` before the
        // order is persisted; the full app-data isn't available at this point.
        valid_from: None,
        // Same as `valid_from`: filled in from the app-data after it has been
        // fetched.
        fast_path: false,
        wait_for_cow: false,
    };
    let onchain_order_placement_event = OnchainOrderPlacement {
        order_uid: ByteArray(order_uid.0),
        sender: ByteArray(*order_placement.sender.0),
        placement_error: quote.err(),
    };
    (onchain_order_placement_event, order)
}

fn extract_order_data_from_onchain_order_placement_event(
    order_placement: &ContractOrderPlacement,
    domain_separator: DomainSeparator,
) -> Result<(OrderData, Address, SigningScheme, OrderUid)> {
    let (signing_scheme, owner) = match order_placement.signature.scheme {
        0 => (
            SigningScheme::Eip1271,
            Address::from_slice(&order_placement.signature.data),
        ),
        1 => (SigningScheme::PreSign, order_placement.sender),
        // Signatures can only be 0 and 1 by definition in the smart contrac:
        // https://github.com/cowprotocol/ethflowcontract/blob/main/src/\
        // interfaces/ICoWSwapOnchainOrders.sol#L10
        _ => bail!("unreachable state while parsing owner"),
    };

    let order_data = OrderData {
        sell_token: order_placement.order.sellToken,
        buy_token: order_placement.order.buyToken,
        receiver: Receiver::new(order_placement.order.receiver),
        sell_amount: order_placement.order.sellAmount,
        buy_amount: order_placement.order.buyAmount,
        valid_to: order_placement.order.validTo,
        app_data: AppDataHash(order_placement.order.appData.0),
        fee_amount: order_placement.order.feeAmount,
        kind: OrderKind::from_contract_bytes(order_placement.order.kind.0)?,
        partially_fillable: order_placement.order.partiallyFillable,
        sell_token_balance: SellTokenSource::from_contract_bytes(
            order_placement.order.sellTokenBalance.0,
        )?,
        buy_token_balance: BuyTokenDestination::from_contract_bytes(
            order_placement.order.buyTokenBalance.0,
        )?,
    };
    let order_uid = order_data.uid(&domain_separator, owner);
    Ok((order_data, owner, signing_scheme, order_uid))
}

/// Populates all app-data-derived order fields before the orders are
/// persisted. Must run before the orders
/// are inserted (it mutates them). Orders whose app-data is unknown,
/// unparseable or names a wrapper that can't be trusted to settle the order
/// are marked invalid.
///
/// In more detail:
///
/// * `enableFastPath` sets `fast_path`
/// * `enableWaitForCow` sets `wait_for_cow`
/// * `validFrom` sets `valid_from`. At most one of the three flags is set:
///   `app_data::parse` fails otherwise, which marks the order invalid.
/// * indexes pre/post hook interactions
///
/// For fast-path orders `valid_from` is intentionally left `NULL`: the
/// autopilot's fast-path handler (`crates/autopilot/src/fast_path.rs`)
/// owns that field and will set it either to `now()` (feature disabled
/// or limit-price check failed) or to `now + exclusivity` when it
/// initiates the fast-path settle. The same goes for wait-for-CoW orders:
/// the run loop sets their `valid_from` to the canonical batch they join.
async fn handle_app_data(
    db: &mut PgConnection,
    orders: &mut [Order],
    trampoline: &HooksTrampoline::Instance,
    wrapper_validator: &order_validation::wrappers::Validator,
) -> Result<()> {
    for order in orders.iter_mut() {
        let appdata_json = database::app_data::fetch(db, &order.app_data)
            .await
            .context("failed to fetch appdata")?;
        let Some(appdata_json) = appdata_json else {
            // The zero hash stands for empty app-data. Any other unknown
            // app-data can't be applied, and an on-chain order can't be
            // rejected at placement, so mark it invalid.
            if order.app_data.0 != [0; 32] {
                tracing::debug!(order = ?order.uid, "marking order invalid: unknown appdata");
                database::onchain_broadcasted_orders::set_placement_error(
                    db,
                    &order.uid,
                    OnchainOrderPlacementError::InvalidOrderData,
                )
                .await
                .context("failed to mark order invalid")?;
            }
            continue;
        };
        let Ok(parsed) = app_data::parse(&appdata_json) else {
            // Unparseable app-data can't be settled correctly, and an on-chain
            // order can't be rejected at placement, so mark it invalid to keep
            // it out of auctions.
            tracing::debug!(order = ?order.uid, "marking order invalid: unparseable appdata");
            database::onchain_broadcasted_orders::set_placement_error(
                db,
                &order.uid,
                OnchainOrderPlacementError::InvalidOrderData,
            )
            .await
            .context("failed to mark order invalid")?;
            continue;
        };

        let wrappers: Vec<_> = parsed.wrappers.iter().map(|w| w.address).collect();
        if let Some(wrapper) = wrapper_validator
            .find_invalid(&wrappers)
            .await
            .with_context(|| format!("failed to validate wrappers of order {:?}", order.uid))?
        {
            tracing::debug!(order = ?order.uid, ?wrapper, "marking order invalid: invalid wrapper");
            database::onchain_broadcasted_orders::set_placement_error(
                db,
                &order.uid,
                OnchainOrderPlacementError::InvalidOrderData,
            )
            .await
            .context("failed to mark order invalid")?;
            continue;
        }

        store_hooks(db, order, &parsed, trampoline).await?;
        // `validFrom` is only honoured for non-fast-path orders; fast-path
        // orders get their `valid_from` from the autopilot's fast-path handler.
        match parsed.execution_mode {
            ExecutionMode::FastPath => order.fast_path = true,
            ExecutionMode::ValidFrom(valid_from) => order.valid_from = Some(i64::from(valid_from)),
            ExecutionMode::WaitForCow => order.wait_for_cow = true,
            ExecutionMode::RegularAuction => {}
        }
    }
    Ok(())
}

async fn store_hooks(
    db: &mut PgConnection,
    order: &Order,
    parsed: &ProtocolAppData,
    trampoline: &HooksTrampoline::Instance,
) -> Result<()> {
    if parsed.hooks.pre.is_empty() && parsed.hooks.post.is_empty() {
        return Ok(());
    }

    let interactions_count = database::orders::next_free_interaction_indices(db, order.uid)
        .await
        .context("failed to fetch interaction count")?;

    let execute_via_trampoline = |hooks: &[app_data::Hook]| {
        trampoline
            .execute(
                hooks
                    .iter()
                    .map(|hook| Hook {
                        target: hook.target,
                        callData: alloy::primitives::Bytes::from(hook.call_data.clone()),
                        gasLimit: U256::from(hook.gas_limit),
                    })
                    .collect(),
            )
            .calldata()
            .to_vec()
    };

    let mut interactions = vec![];
    if !parsed.hooks.pre.is_empty() {
        interactions.push((
            order.uid,
            database::orders::Interaction {
                target: ByteArray(trampoline.address().0.0),
                value: 0.into(),
                data: execute_via_trampoline(&parsed.hooks.pre),
                index: interactions_count.next_pre_interaction_index,
                execution: database::orders::ExecutionTime::Pre,
            },
        ));
    }
    if !parsed.hooks.post.is_empty() {
        interactions.push((
            order.uid,
            database::orders::Interaction {
                target: ByteArray(trampoline.address().0.0),
                value: 0.into(),
                data: execute_via_trampoline(&parsed.hooks.post),
                index: interactions_count.next_post_interaction_index,
                execution: database::orders::ExecutionTime::Post,
            },
        ));
    }

    database::orders::insert_or_overwrite_interactions(db, &interactions)
        .await
        .context("could not insert interactions for order")
}

#[derive(prometheus_metric_storage::MetricStorage, Clone, Debug)]
#[metric(subsystem = "onchain_orders")]
struct Metrics {
    /// Keeps track of errors in picking up onchain orders.
    /// Note that an order might be created even if an error is encountered.
    #[metric(labels("error_type"))]
    onchain_order_errors: prometheus::IntCounterVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Self::instance(observe::metrics::get_storage_registry())
            .expect("unexpected error getting metrics instance")
    }

    fn inc_onchain_order_errors(&self, error_label: &str) {
        self.onchain_order_errors
            .with_label_values(&[error_label])
            .inc();
    }
}

#[cfg(test)]
mod test {
    #![allow(non_snake_case)]

    use {
        super::*,
        alloy::{
            primitives::{Bytes, U256},
            providers::{Provider, ProviderBuilder, mock::Asserter},
            sol_types::SolCall,
        },
        contracts::CoWSwapOnchainOrders,
        database::{byte_array::ByteArray, onchain_broadcasted_orders::OnchainOrderPlacement},
        ethrpc::Web3,
        model::{
            DomainSeparator,
            order::{BuyTokenDestination, OrderData, OrderKind, SellTokenSource},
            signature::SigningScheme,
        },
        number::conversions::u256_to_big_decimal,
        serde_json::json,
        shared::{
            db_order_conversions::{
                buy_token_destination_into,
                order_kind_into,
                sell_token_source_into,
                signing_scheme_into,
            },
            fee::FeeParameters,
            order_quoting::{MockOrderQuoting, Quote, QuoteData},
        },
        sqlx::PgPool,
    };

    #[test]
    fn test_extract_order_data_from_onchain_order_placement_event() {
        let sender = Address::from([4; 20]);
        let owner = Address::from([6; 20]);

        let sellToken = Address::from([1; 20]);
        let buyToken = Address::from([2; 20]);
        let receiver = Address::from([3; 20]);
        let sellAmount = U256::from(10);
        let buyAmount = U256::from(11);
        let validTo = 1;
        let appData = [5u8; 32].into();
        let feeAmount = U256::from(12);
        let kind = OrderKind::SELL.into();
        let partiallyFillable = true;
        let sellTokenBalance = SellTokenSource::ERC20.into();
        let buyTokenBalance = BuyTokenDestination::ERC20.into();

        let order_placement = ContractOrderPlacement {
            sender: Address::from([4; 20]),
            order: CoWSwapOnchainOrders::GPv2Order::Data {
                sellToken,
                buyToken,
                receiver,
                sellAmount,
                buyAmount,
                validTo,
                appData,
                feeAmount,
                kind,
                partiallyFillable,
                sellTokenBalance,
                buyTokenBalance,
            },
            signature: CoWSwapOnchainOrders::ICoWSwapOnchainOrders::OnchainSignature {
                scheme: 0,
                data: owner.0.into(),
            },
            data: vec![0u8, 0u8, 1u8, 2u8, 0u8, 0u8, 1u8, 2u8, 0u8, 0u8, 1u8, 2u8].into(),
        };
        let domain_separator = DomainSeparator([7u8; 32]);
        let (order_data, owner, signing_scheme, order_uid) =
            extract_order_data_from_onchain_order_placement_event(
                &order_placement,
                domain_separator,
            )
            .unwrap();
        let expected_order_data = OrderData {
            sell_token: sellToken,
            buy_token: buyToken,
            receiver: Receiver::new(receiver),
            sell_amount: sellAmount,
            buy_amount: buyAmount,
            valid_to: validTo,
            app_data: AppDataHash(appData.0),
            fee_amount: feeAmount,
            kind: OrderKind::Sell,
            partially_fillable: order_placement.order.partiallyFillable,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };
        let expected_uid = expected_order_data.uid(&domain_separator, owner);
        assert_eq!(sender, order_placement.sender);
        assert_eq!(signing_scheme, SigningScheme::Eip1271);
        assert_eq!(order_data, expected_order_data);
        assert_eq!(expected_uid, order_uid);

        let receiver = Address::ZERO;
        let order_placement = ContractOrderPlacement {
            sender: Address::from([4; 20]),
            order: CoWSwapOnchainOrders::GPv2Order::Data {
                sellToken,
                buyToken,
                receiver,
                sellAmount,
                buyAmount,
                validTo,
                appData,
                feeAmount,
                kind,
                partiallyFillable,
                sellTokenBalance,
                buyTokenBalance,
            },
            signature: CoWSwapOnchainOrders::ICoWSwapOnchainOrders::OnchainSignature {
                scheme: 1,
                data: owner.0.into(),
            },
            data: vec![0u8, 0u8, 1u8, 2u8, 0u8, 0u8, 1u8, 2u8, 0u8, 0u8, 1u8, 2u8].into(),
        };

        let (order_data, owner, signing_scheme, _) =
            extract_order_data_from_onchain_order_placement_event(
                &order_placement,
                domain_separator,
            )
            .unwrap();
        let expected_order_data = OrderData {
            sell_token: sellToken,
            buy_token: buyToken,
            receiver: Receiver::OWNER,
            sell_amount: sellAmount,
            buy_amount: buyAmount,
            valid_to: validTo,
            app_data: AppDataHash(appData.0),
            fee_amount: feeAmount,
            kind: OrderKind::Sell,
            partially_fillable: order_placement.order.partiallyFillable,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };
        assert_eq!(order_data, expected_order_data);
        assert_eq!(signing_scheme, SigningScheme::PreSign);
        assert_eq!(owner, sender);
    }

    #[test]
    fn test_convert_onchain_order_placement_with_non_zero_fee() {
        let sell_token = Address::from([1; 20]);
        let buy_token = Address::from([2; 20]);
        let receiver = Address::from([3; 20]);
        let sender = Address::from([4; 20]);
        let sell_amount = U256::from(10);
        let buy_amount = U256::from(11);
        let valid_to = 1u32;
        let app_data = [11u8; 32];
        let fee_amount = U256::from(12);
        let owner = Address::from([5; 20]);

        let order_data = OrderData {
            sell_token,
            buy_token,
            receiver: Receiver::new(receiver),
            sell_amount,
            buy_amount,
            valid_to,
            app_data: AppDataHash(app_data),
            fee_amount,
            kind: OrderKind::Sell,
            partially_fillable: false,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };

        let order_placement = ContractOrderPlacement {
            sender,
            order: contracts::CoWSwapOnchainOrders::GPv2Order::Data {
                sellToken: sell_token,
                buyToken: buy_token,
                receiver,
                sellAmount: sell_amount,
                buyAmount: buy_amount,
                validTo: valid_to,
                appData: app_data.into(),
                feeAmount: fee_amount,
                kind: OrderKind::SELL.into(),
                partiallyFillable: false,
                sellTokenBalance: SellTokenSource::ERC20.into(),
                buyTokenBalance: BuyTokenDestination::ERC20.into(),
            },
            signature: contracts::CoWSwapOnchainOrders::ICoWSwapOnchainOrders::OnchainSignature {
                scheme: 0,
                data: owner.0.into(),
            },
            data: Default::default(),
        };
        let settlement_contract = Address::repeat_byte(8);
        let order_uid = OrderUid([9u8; 56]);
        let signing_scheme = SigningScheme::Eip1271;
        let event_timestamp = 234354345;
        // Non-zero fee orders don't get quoted; the error is recorded on the
        // placement while the order itself is still indexed.
        let (onchain_order_placement, order) = convert_onchain_order_placement(
            &order_placement,
            event_timestamp,
            Err(OnchainOrderPlacementError::NonZeroFee),
            order_data,
            signing_scheme,
            order_uid,
            owner,
            settlement_contract,
            Metrics::get(),
        );
        let expected_order_data = OrderData {
            sell_token,
            buy_token,
            receiver: Receiver::new(receiver),
            sell_amount,
            buy_amount,
            valid_to,
            app_data: AppDataHash(app_data),
            fee_amount,
            kind: OrderKind::Sell,
            partially_fillable: order_placement.order.partiallyFillable,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };
        let expected_onchain_order_placement = OnchainOrderPlacement {
            order_uid: ByteArray(order_uid.0),
            sender: ByteArray(order_placement.sender.0.0),
            placement_error: Some(OnchainOrderPlacementError::NonZeroFee),
        };
        let expected_order = database::orders::Order {
            uid: ByteArray(order_uid.0),
            owner: ByteArray(owner.0.0),
            creation_timestamp: order.creation_timestamp, /* Using the actual result to keep test
                                                           * simple */
            sell_token: ByteArray(expected_order_data.sell_token.0.0),
            buy_token: ByteArray(expected_order_data.buy_token.0.0),
            receiver: ByteArray(*expected_order_data.receiver.raw_bytes()),
            sell_amount: u256_to_big_decimal(&expected_order_data.sell_amount),
            buy_amount: u256_to_big_decimal(&expected_order_data.buy_amount),
            valid_to: expected_order_data.valid_to as i64,
            app_data: ByteArray(expected_order_data.app_data.0),
            fee_amount: u256_to_big_decimal(&expected_order_data.fee_amount),
            kind: order_kind_into(expected_order_data.kind),
            partially_fillable: expected_order_data.partially_fillable,
            signature: order_placement.signature.data.to_vec(),
            signing_scheme: signing_scheme_into(SigningScheme::Eip1271),
            settlement_contract: ByteArray(settlement_contract.0.into()),
            sell_token_balance: sell_token_source_into(expected_order_data.sell_token_balance),
            buy_token_balance: buy_token_destination_into(expected_order_data.buy_token_balance),
            cancellation_timestamp: None,
            valid_from: None,
            fast_path: false,
            wait_for_cow: false,
        };
        assert_eq!(onchain_order_placement, expected_onchain_order_placement);
        assert_eq!(order, expected_order);
    }

    #[test]
    fn test_convert_onchain_limit_order_placement() {
        let sell_token = Address::from([1; 20]);
        let buy_token = Address::from([2; 20]);
        let receiver = Address::from([3; 20]);
        let sender = Address::from([4; 20]);
        let sell_amount = U256::from(10);
        let buy_amount = U256::from(11);
        let valid_to = 1u32;
        let app_data = [11u8; 32];
        let fee_amount = U256::ZERO;
        let owner = Address::from([5; 20]);
        let order_data = OrderData {
            sell_token,
            buy_token,
            receiver: Receiver::new(receiver),
            sell_amount,
            buy_amount,
            valid_to,
            app_data: AppDataHash(app_data),
            fee_amount,
            kind: OrderKind::Sell,
            partially_fillable: false,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };
        let order_placement = ContractOrderPlacement {
            sender,
            order: contracts::CoWSwapOnchainOrders::GPv2Order::Data {
                sellToken: sell_token,
                buyToken: buy_token,
                receiver,
                sellAmount: sell_amount,
                buyAmount: buy_amount,
                validTo: valid_to,
                appData: app_data.into(),
                feeAmount: fee_amount,
                kind: OrderKind::SELL.into(),
                partiallyFillable: false,
                sellTokenBalance: SellTokenSource::ERC20.into(),
                buyTokenBalance: BuyTokenDestination::ERC20.into(),
            },
            signature: contracts::CoWSwapOnchainOrders::ICoWSwapOnchainOrders::OnchainSignature {
                scheme: 0,
                data: owner.0.into(),
            },
            data: Default::default(),
        };
        let settlement_contract = Address::repeat_byte(8);
        let quote = Quote {
            sell_amount,
            buy_amount: buy_amount / U256::from(2),
            ..Default::default()
        };
        let order_uid = OrderUid([9u8; 56]);
        let signing_scheme = SigningScheme::Eip1271;
        let (onchain_order_placement, order) = convert_onchain_order_placement(
            &order_placement,
            345634,
            Ok(quote),
            order_data,
            signing_scheme,
            order_uid,
            owner,
            settlement_contract,
            Metrics::get(),
        );
        let expected_order_data = OrderData {
            sell_token,
            buy_token,
            receiver: Receiver::new(receiver),
            sell_amount,
            buy_amount,
            valid_to,
            app_data: AppDataHash(app_data),
            fee_amount: alloy::primitives::U256::ZERO,
            kind: OrderKind::Sell,
            partially_fillable: order_placement.order.partiallyFillable,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };
        let expected_onchain_order_placement = OnchainOrderPlacement {
            order_uid: ByteArray(order_uid.0),
            sender: ByteArray(order_placement.sender.0.0),
            placement_error: None,
        };
        let expected_order = database::orders::Order {
            uid: ByteArray(order_uid.0),
            owner: ByteArray(owner.0.0),
            creation_timestamp: order.creation_timestamp, /* Using the actual result to keep test
                                                           * simple */
            sell_token: ByteArray(expected_order_data.sell_token.0.0),
            buy_token: ByteArray(expected_order_data.buy_token.0.0),
            receiver: ByteArray(*expected_order_data.receiver.raw_bytes()),
            sell_amount: u256_to_big_decimal(&expected_order_data.sell_amount),
            buy_amount: u256_to_big_decimal(&expected_order_data.buy_amount),
            valid_to: expected_order_data.valid_to as i64,
            app_data: ByteArray(expected_order_data.app_data.0),
            fee_amount: u256_to_big_decimal(&fee_amount),
            kind: order_kind_into(expected_order_data.kind),
            partially_fillable: expected_order_data.partially_fillable,
            signature: order_placement.signature.data.to_vec(),
            signing_scheme: signing_scheme_into(SigningScheme::Eip1271),
            settlement_contract: ByteArray(settlement_contract.0.into()),
            sell_token_balance: sell_token_source_into(expected_order_data.sell_token_balance),
            buy_token_balance: buy_token_destination_into(expected_order_data.buy_token_balance),
            cancellation_timestamp: None,
            valid_from: None,
            fast_path: false,
            wait_for_cow: false,
        };
        assert_eq!(onchain_order_placement, expected_onchain_order_placement);
        assert_eq!(order, expected_order);
    }

    #[ignore]
    #[tokio::test]
    async fn extract_custom_and_general_order_data_matches_quotes_with_correct_events() {
        let sell_token = Address::from([1; 20]);
        let buy_token = Address::from([2; 20]);
        let receiver = Address::from([3; 20]);
        let sender = Address::from([4; 20]);
        let sell_amount = U256::from(10);
        let buy_amount = U256::from(11);
        let valid_to = 1u32;
        let app_data = [5u8; 32];
        let fee_amount = U256::ZERO;
        let owner = Address::from([6; 20]);
        let order_placement = ContractOrderPlacement {
            sender,
            order: contracts::CoWSwapOnchainOrders::GPv2Order::Data {
                sellToken: sell_token,
                buyToken: buy_token,
                receiver,
                sellAmount: sell_amount,
                buyAmount: buy_amount,
                validTo: valid_to,
                appData: app_data.into(),
                feeAmount: fee_amount,
                kind: OrderKind::SELL.into(),
                partiallyFillable: true,
                sellTokenBalance: SellTokenSource::ERC20.into(),
                buyTokenBalance: BuyTokenDestination::ERC20.into(),
            },
            signature: contracts::CoWSwapOnchainOrders::ICoWSwapOnchainOrders::OnchainSignature {
                scheme: 0,
                data: owner.0.into(),
            },
            data: vec![0u8, 0u8, 1u8, 2u8, 0u8, 0u8, 1u8, 2u8, 0u8, 0u8, 1u8, 2u8].into(),
        };

        let log_1 = Log {
            block_number: Some(1),
            log_index: Some(0),
            ..Default::default()
        };
        let event_data_1 = ContractEvent::OrderPlacement(order_placement.clone());
        let log_2 = Log {
            block_number: Some(3),
            log_index: Some(0),
            ..Default::default()
        };
        let mut order_placement_2 = order_placement.clone();
        // With the following operation, we will create an invalid event data,
        // and hence the whole event parsing process will produce an
        // error for this event.
        order_placement_2.data = vec![].into();
        let event_data_2 = ContractEvent::OrderPlacement(order_placement_2);
        let domain_separator = DomainSeparator([7u8; 32]);
        let mut order_quoter = MockOrderQuoting::new();
        let quote = Quote {
            id: Some(0i64),
            data: QuoteData {
                sell_token,
                buy_token,
                quoted_sell_amount: sell_amount.checked_sub(U256::from(1)).unwrap(),
                quoted_buy_amount: buy_amount.checked_sub(U256::from(1)).unwrap(),
                fee_parameters: FeeParameters {
                    gas_amount: 2.0f64,
                    gas_price: 3.0f64,
                    sell_token_price: 4.0f64,
                },
                ..Default::default()
            },
            sell_amount,
            buy_amount,
            fee_amount,
        };
        let cloned_quote = quote.clone();
        order_quoter
            .expect_find_quote()
            .returning(move |_, _| Ok(cloned_quote.clone()));
        let mut custom_onchain_order_parser = MockOnchainOrderParsing::<u8, u8>::new();
        custom_onchain_order_parser
            .expect_parse_custom_event_data()
            .returning(|_| {
                Ok(vec![(
                    EventIndex {
                        block_number: 1i64,
                        log_index: 0i64,
                    },
                    OnchainOrderCustomData {
                        quote_id: 0i64,
                        additional_data: Some(2u8),
                    },
                )])
            });
        custom_onchain_order_parser
            .expect_append_custom_order_info_to_db()
            .returning(|_, _| Ok(()));
        custom_onchain_order_parser
            .expect_customized_event_data_for_event_index()
            .returning(|_, _, _, _| 1u8);
        let web3 = Web3::new_from_env();
        let onchain_order_parser = OnchainOrderParser {
            db: Postgres {
                pool: PgPool::connect_lazy("postgresql://").unwrap(),
                config: Default::default(),
            },
            trampoline: HooksTrampoline::Instance::deployed(&web3.provider)
                .await
                .unwrap(),
            wrapper_validator: order_validation::wrappers::Validator::new(
                GPv2AllowListAuthentication::Instance::new(Address::ZERO, web3.provider.clone()),
                Address::ZERO,
            ),
            web3,
            quoter: Arc::new(order_quoter),
            custom_onchain_data_parser: Box::new(custom_onchain_order_parser),
            domain_separator,
            settlement_contract: Address::ZERO,
            metrics: Metrics::get(),
        };
        let result = onchain_order_parser
            .extract_custom_and_general_order_data(vec![
                (event_data_1, log_1),
                (event_data_2, log_2),
            ])
            .await
            .unwrap();
        let expected_order_data = OrderData {
            sell_token,
            buy_token,
            receiver: Receiver::new(receiver),
            sell_amount,
            buy_amount,
            valid_to,
            app_data: AppDataHash(app_data),
            fee_amount,
            kind: OrderKind::Sell,
            partially_fillable: order_placement.order.partiallyFillable,
            sell_token_balance: SellTokenSource::Erc20,
            buy_token_balance: BuyTokenDestination::Erc20,
        };
        let expected_uid = expected_order_data.uid(&domain_separator, owner);
        let expected_event_index = EventIndex {
            block_number: 1,
            log_index: 0,
        };
        let expected_quote = database::orders::Quote {
            order_uid: ByteArray(expected_uid.0),
            gas_amount: quote.data.fee_parameters.gas_amount,
            gas_price: quote.data.fee_parameters.gas_price,
            sell_token_price: quote.data.fee_parameters.sell_token_price,
            sell_amount: u256_to_big_decimal(&quote.sell_amount),
            buy_amount: u256_to_big_decimal(&quote.buy_amount),
            solver: ByteArray(*quote.data.solver.0),
            verified: quote.data.verified,
            metadata: quote.data.metadata.clone().try_into().unwrap(),
            quote_id: Some(0i64),
        };
        assert_eq!(result.1, vec![Some(expected_quote)]);
        assert_eq!(
            result.2,
            vec![(
                expected_event_index,
                OnchainOrderPlacement {
                    order_uid: ByteArray(expected_uid.0),
                    sender: ByteArray(sender.0.0),
                    placement_error: None,
                },
            )]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_handle_app_data_marks_orders_with_invalid_wrappers_invalid() {
        let db = Postgres::with_defaults().await.unwrap();
        let mut ex = db.pool.begin().await.unwrap();
        database::clear_DANGER_(&mut ex).await.unwrap();

        let settlement = Address::repeat_byte(0x90);
        let unauthorized = Address::repeat_byte(1);
        let wrapper = Address::repeat_byte(2);
        let mut orders = Vec::new();
        for (i, wrapper) in [unauthorized, wrapper].into_iter().enumerate() {
            let app_data = ByteArray([i as u8; 32]);
            let document = json!({"metadata": {"wrappers": [{"address": wrapper, "data": "0x"}]}});
            database::app_data::insert(&mut ex, &app_data, document.to_string().as_bytes())
                .await
                .unwrap();
            let order = Order {
                uid: ByteArray([i as u8; 56]),
                app_data,
                ..Default::default()
            };
            database::onchain_broadcasted_orders::insert_onchain_order(
                &mut ex,
                &EventIndex::default(),
                &OnchainOrderPlacement {
                    order_uid: order.uid,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            orders.push(order);
        }

        // Orders get processed sequentially so the responses are consumed in
        // the same order.
        let asserter = Asserter::new();
        let is_solver = |is_solver: bool| {
            Bytes::from(
                GPv2AllowListAuthentication::GPv2AllowListAuthentication::isSolverCall::abi_encode_returns(
                    &is_solver,
                ),
            )
        };
        asserter.push_success(&is_solver(false));
        asserter.push_success(&is_solver(true));
        asserter.push_success(&Bytes::from(
            contracts::ICowWrapper::ICowWrapper::SETTLEMENTCall::abi_encode_returns(&settlement),
        ));
        let provider = ProviderBuilder::new()
            .connect_mocked_client(asserter)
            .erased();
        handle_app_data(
            &mut ex,
            &mut orders,
            &HooksTrampoline::Instance::new(Address::ZERO, provider.clone()),
            &order_validation::wrappers::Validator::new(
                GPv2AllowListAuthentication::Instance::new(Address::ZERO, provider),
                settlement,
            ),
        )
        .await
        .unwrap();

        let expected = [Some(OnchainOrderPlacementError::InvalidOrderData), None];
        for (order, expected) in orders.iter().zip(expected) {
            let placement = database::onchain_broadcasted_orders::read_order(&mut ex, &order.uid)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(placement.placement_error, expected);
        }
    }

    fn event_log(block_number: u64, block_timestamp: Option<u64>) -> (ContractEvent, Log) {
        let event = ContractEvent::OrderInvalidation(OrderInvalidation {
            orderUid: Default::default(),
        });
        let log = Log {
            block_number: Some(block_number),
            block_timestamp,
            ..Default::default()
        };
        (event, log)
    }

    #[tokio::test]
    async fn block_timestamps_are_taken_from_logs() {
        // An empty asserter fails every request, so any RPC call fails the
        // test.
        let provider = ProviderBuilder::new()
            .connect_mocked_client(Asserter::new())
            .erased();
        let events = [event_log(1, Some(100)), event_log(2, Some(200))];

        let timestamps = get_block_numbers_of_events(&provider, &events)
            .await
            .unwrap();

        assert_eq!(timestamps, HashMap::from([(1, 100), (2, 200)]));
    }

    #[tokio::test]
    async fn missing_block_timestamps_are_fetched_once_per_block() {
        let asserter = Asserter::new();
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.inner.timestamp = 200;
        asserter.push_success(&block);
        let provider = ProviderBuilder::new()
            .connect_mocked_client(asserter)
            .erased();
        let events = [
            event_log(1, Some(100)),
            // timestamp already known from another log of the same block
            event_log(1, None),
            event_log(2, None),
            event_log(2, None),
        ];

        let timestamps = get_block_numbers_of_events(&provider, &events)
            .await
            .unwrap();

        assert_eq!(timestamps, HashMap::from([(1, 100), (2, 200)]));
    }
}
