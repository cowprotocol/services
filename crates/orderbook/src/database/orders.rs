use {
    super::Postgres,
    crate::dto::TokenMetadata,
    alloy::primitives::{Address, B256, map::HashSet},
    anyhow::{Context as _, Result},
    app_data::AppDataHash,
    async_trait::async_trait,
    bigdecimal::ToPrimitive,
    chrono::{DateTime, Utc},
    database::{
        byte_array::ByteArray,
        order_events::{OrderEvent, OrderEventLabel, insert_order_event},
        orders::{self, FullOrder, OrderKind as DbOrderKind},
    },
    futures::{FutureExt, StreamExt, stream::TryStreamExt, try_join},
    model::{
        order::{
            EthflowData,
            Interactions,
            OnchainOrderData,
            Order,
            OrderData,
            OrderMetadata,
            OrderStatus,
            OrderUid,
        },
        quote::QuoteId,
        signature::Signature,
        time::now_in_epoch_seconds,
    },
    num::Zero,
    number::conversions::{big_decimal_to_big_uint, big_decimal_to_u256, u256_to_big_decimal},
    shared::{
        db_order_conversions::{
            buy_token_destination_from,
            buy_token_destination_into,
            extract_interactions,
            onchain_order_placement_error_from,
            order_kind_from,
            order_kind_into,
            order_quote_into_model,
            sell_token_source_from,
            sell_token_source_into,
            signing_scheme_from,
            signing_scheme_into,
        },
        fee::FeeParameters,
        order_validation::{Amounts, LimitOrderCounting, is_order_outside_market_price},
    },
    sqlx::{Connection, PgConnection, types::BigDecimal},
    std::convert::TryInto,
};

#[cfg_attr(test, mockall::automock)]
#[async_trait::async_trait]
pub trait OrderStoring: Send + Sync {
    async fn insert_order(
        &self,
        order: &Order,
        quote_id: Option<QuoteId>,
    ) -> Result<(), InsertionError>;
    async fn cancel_orders(&self, order_uids: Vec<OrderUid>, now: DateTime<Utc>) -> Result<()>;
    async fn cancel_order(&self, order_uid: &OrderUid, now: DateTime<Utc>) -> Result<()>;
    async fn replace_order(
        &self,
        old_order: &OrderUid,
        new_order: &Order,
        quote_id: Option<QuoteId>,
    ) -> Result<(), InsertionError>;
    async fn orders_for_tx(&self, tx_hash: &B256) -> Result<Vec<Order>>;
    /// All orders of a single user ordered by creation date descending (newest
    /// orders first).
    async fn user_orders(
        &self,
        owner: &Address,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<Vec<Order>>;
    async fn latest_order_event(&self, order_uid: &OrderUid) -> Result<Option<OrderEvent>>;
    async fn single_order(&self, uid: &OrderUid) -> Result<Option<Order>>;
    async fn many_orders(&self, uids: &[OrderUid]) -> Result<Vec<(OrderUid, Result<Order>)>>;
}

#[derive(Debug)]
pub enum InsertionError {
    DuplicatedRecord,
    DbError(sqlx::Error),
    /// Full app data to be inserted doesn't match existing.
    AppDataMismatch(Vec<u8>),
    MetadataSerializationFailed(serde_json::Error),
}

impl From<sqlx::Error> for InsertionError {
    fn from(err: sqlx::Error) -> Self {
        Self::DbError(err)
    }
}

/// Applies the needed DB modification to cancel a single order.
async fn cancel_order(
    ex: &mut PgConnection,
    order_uid: &OrderUid,
    now: DateTime<Utc>,
) -> Result<()> {
    let uid = ByteArray(order_uid.0);
    insert_order_event(
        ex,
        &OrderEvent {
            order_uid: uid,
            timestamp: now,
            label: OrderEventLabel::Cancelled,
            reason: None,
        },
    )
    .await?;
    database::orders::cancel_order(ex, &uid, now).await?;
    Ok(())
}

async fn insert_order(
    order: &Order,
    quote_id: Option<QuoteId>,
    ex: &mut PgConnection,
) -> Result<(), InsertionError> {
    let order_uid = ByteArray(order.metadata.uid.0);
    insert_order_event(
        ex,
        &OrderEvent {
            order_uid,
            timestamp: Utc::now(),
            label: OrderEventLabel::Created,
            reason: None,
        },
    )
    .await?;
    let interactions = std::iter::empty()
        .chain(
            order
                .interactions
                .pre
                .iter()
                .map(|interaction| (interaction, database::orders::ExecutionTime::Pre)),
        )
        .chain(
            order
                .interactions
                .post
                .iter()
                .map(|interaction| (interaction, database::orders::ExecutionTime::Post)),
        )
        .enumerate()
        .map(
            |(index, (interaction, execution))| database::orders::Interaction {
                target: ByteArray(*interaction.target.0),
                value: u256_to_big_decimal(&interaction.value),
                data: interaction.call_data.clone(),
                index: index
                    .try_into()
                    .expect("interactions count cannot overflow a i32"),
                execution,
            },
        )
        .collect::<Vec<_>>();

    let db_order = database::orders::Order {
        uid: order_uid,
        owner: ByteArray(order.metadata.owner.0.0),
        creation_timestamp: order.metadata.creation_date,
        sell_token: ByteArray(order.data.sell_token.0.0),
        buy_token: ByteArray(order.data.buy_token.0.0),
        receiver: ByteArray(*order.data.receiver.raw_bytes()),
        sell_amount: u256_to_big_decimal(&order.data.sell_amount),
        buy_amount: u256_to_big_decimal(&order.data.buy_amount),
        valid_to: order.data.valid_to as i64,
        app_data: ByteArray(order.data.app_data.0),
        fee_amount: u256_to_big_decimal(&order.data.fee_amount),
        kind: order_kind_into(order.data.kind),
        partially_fillable: order.data.partially_fillable,
        signature: order.signature.to_bytes(),
        signing_scheme: signing_scheme_into(order.signature.scheme()),
        settlement_contract: ByteArray(order.metadata.settlement_contract.0.0),
        sell_token_balance: sell_token_source_into(order.data.sell_token_balance),
        buy_token_balance: buy_token_destination_into(order.data.buy_token_balance),
        cancellation_timestamp: None,
        valid_from: order.metadata.valid_from.map(i64::from),
        fast_path: order.metadata.fast_path,
        wait_for_cow: order.metadata.wait_for_cow,
    };

    database::orders::insert_order(ex, &db_order)
        .await
        .map_err(|err| {
            if database::orders::is_duplicate_record_error(&err) {
                InsertionError::DuplicatedRecord
            } else {
                InsertionError::DbError(err)
            }
        })?;
    database::orders::insert_interactions(ex, &db_order.uid, &interactions)
        .await
        .map_err(InsertionError::DbError)?;

    if let Some(quote) = order.metadata.quote.as_ref() {
        let db_quote = database::orders::Quote {
            order_uid,
            // safe to unwrap as these values were converted from f64 previously
            gas_amount: quote.gas_amount.to_f64().unwrap(),
            gas_price: quote.gas_price.to_f64().unwrap(),
            sell_token_price: quote.sell_token_price.to_f64().unwrap(),
            sell_amount: u256_to_big_decimal(&quote.sell_amount),
            buy_amount: u256_to_big_decimal(&quote.buy_amount),
            solver: ByteArray(quote.solver.0.0),
            verified: quote.verified,
            metadata: quote.metadata.clone(),
            quote_id,
        };
        database::orders::insert_quote(ex, &db_quote)
            .await
            .map_err(InsertionError::DbError)?;
    }

    Ok(())
}

#[async_trait::async_trait]
impl OrderStoring for Postgres {
    async fn insert_order(
        &self,
        order: &Order,
        quote_id: Option<QuoteId>,
    ) -> Result<(), InsertionError> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["insert_order"])
            .start_timer();

        let mut connection = self.pool.acquire().await?;
        let mut ex = connection.begin().await?;

        insert_order(order, quote_id, &mut ex).await?;
        Self::insert_order_app_data(order, &mut ex).await?;

        ex.commit().await?;
        Ok(())
    }

    async fn cancel_orders(&self, order_uids: Vec<OrderUid>, now: DateTime<Utc>) -> Result<()> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["cancel_orders"])
            .start_timer();

        let mut connection = self.pool.begin().await?;
        for order_uid in order_uids {
            cancel_order(&mut connection, &order_uid, now).await?;
        }
        connection
            .commit()
            .await
            .context("commit cancel multiple orders")
    }

    async fn cancel_order(&self, order_uid: &OrderUid, now: DateTime<Utc>) -> Result<()> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["cancel_order"])
            .start_timer();

        let mut ex = self.pool.begin().await?;
        cancel_order(&mut ex, order_uid, now).await?;
        ex.commit().await.context("commit cancel single order")
    }

    async fn replace_order(
        &self,
        old_order: &model::order::OrderUid,
        new_order: &model::order::Order,
        quote_id: Option<QuoteId>,
    ) -> anyhow::Result<(), super::orders::InsertionError> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["replace_order"])
            .start_timer();

        let old_order = *old_order;
        let new_order = new_order.clone();
        let mut connection = self.pool.acquire().await?;
        connection
            .transaction(move |ex| {
                async move {
                    database::orders::cancel_order(
                        ex,
                        &ByteArray(old_order.0),
                        new_order.metadata.creation_date,
                    )
                    .await?;
                    insert_order(&new_order, quote_id, ex).await?;
                    Self::insert_order_app_data(&new_order, ex).await?;

                    Ok(())
                }
                .boxed()
            })
            .await
    }

    async fn single_order(&self, uid: &OrderUid) -> Result<Option<Order>> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["single_order"])
            .start_timer();

        let mut ex = self.pool.acquire().await?;

        match orders::single_full_order_with_quote(&mut ex, &ByteArray(uid.0)).await? {
            Some(order_with_quote) => {
                let (order, quote) = order_with_quote.into_order_and_quote();
                Some(full_order_with_quote_into_model_order(
                    order,
                    quote.as_ref(),
                ))
            }
            None => {
                // try to find the order in the JIT orders table
                database::jit_orders::get_by_id(&mut ex, &ByteArray(uid.0))
                    .await?
                    .map(full_order_into_model_order)
            }
        }
        .transpose()
    }

    async fn many_orders(&self, uids: &[OrderUid]) -> Result<Vec<(OrderUid, Result<Order>)>> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["many_orders"])
            .start_timer();
        // Deduplicate order UIDs
        let uids = uids
            .iter()
            .map(|uid| ByteArray(uid.0))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        // Each query acquires its own connection and releases it once done.
        // Acquiring both connections upfront would hold one while waiting for
        // the other, which deadlocks the pool when enough of these requests
        // run concurrently.
        let (orders, jit_orders) = try_join!(
            async {
                let mut ex = self.pool.acquire().await?;
                database::orders::many_full_orders_with_quotes(&mut ex, &uids).await
            },
            // JIT orders are fetched without quotes as they are created by
            // solvers at settlement time
            async {
                let mut ex = self.pool.acquire().await?;
                database::jit_orders::get_many_by_uid(&mut ex, &uids).await
            }
        )?;
        Ok(orders
            .into_iter()
            .map(|order| {
                let (order, quote) = order.into_order_and_quote();
                let uid = OrderUid(order.uid.0);
                let result =
                    full_order_with_quote_into_model_order(order, quote.as_ref()).map_err(|err| {
                        tracing::warn!(?err, "Error converting into model order");
                        err.context("Error converting into model order")
                    });
                (uid, result)
            })
            .chain(jit_orders.into_iter().map(|order| {
                let uid = OrderUid(order.uid.0);
                let result = full_order_into_model_order(order).map_err(|err| {
                    tracing::warn!(?err, "Error converting Jit order into model order");
                    err.context("Error converting Jit order into model order")
                });
                (uid, result)
            }))
            .collect())
    }

    async fn orders_for_tx(&self, tx_hash: &B256) -> Result<Vec<Order>> {
        tokio::try_join!(
            self.user_order_for_tx(tx_hash),
            self.jit_orders_for_tx(tx_hash)
        )
        .map(|(mut user_orders, jit_orders)| {
            user_orders.extend(jit_orders);
            user_orders
        })
    }

    async fn user_orders(
        &self,
        owner: &Address,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<Vec<Order>> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["user_orders"])
            .start_timer();

        let mut ex = self.pool.acquire().await?;
        database::order_history::user_orders(
            &mut ex,
            &ByteArray(owner.0.0),
            i64::try_from(offset).unwrap_or(i64::MAX),
            limit.map(|l| i64::try_from(l).unwrap_or(i64::MAX)),
        )
        .map(|result| match result {
            Ok(order) => full_order_into_model_order(order),
            Err(err) => Err(anyhow::Error::from(err)),
        })
        .try_collect()
        .await
    }

    async fn latest_order_event(&self, order_uid: &OrderUid) -> Result<Option<OrderEvent>> {
        let mut ex = self.pool.acquire().await?;
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["latest_order_event"])
            .start_timer();

        database::order_events::get_latest(&mut ex, &ByteArray(order_uid.0))
            .await
            .context("order_events::get_latest")
    }
}

impl Postgres {
    /// Retrieve all user posted orders for a given transaction.
    pub async fn user_order_for_tx(&self, tx_hash: &B256) -> Result<Vec<Order>> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["user_order_for_tx"])
            .start_timer();

        let mut ex = self.pool.acquire().await?;
        database::orders::full_orders_in_tx(&mut ex, &ByteArray(tx_hash.0))
            .map(|result| match result {
                Ok(order) => full_order_into_model_order(order),
                Err(err) => Err(anyhow::Error::from(err)),
            })
            .try_collect()
            .await
    }

    /// Retrieve all JIT orders for a given transaction.
    pub async fn jit_orders_for_tx(&self, tx_hash: &B256) -> Result<Vec<Order>> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["jit_orders_for_tx"])
            .start_timer();

        let mut ex = self.pool.acquire().await?;
        database::jit_orders::get_by_tx(&mut ex, &ByteArray(tx_hash.0))
            .await?
            .into_iter()
            .map(full_order_into_model_order)
            .collect::<Result<Vec<_>>>()
    }

    pub async fn token_metadata(&self, token: &Address) -> Result<TokenMetadata> {
        let (first_trade_block, native_price): (Option<u32>, Option<alloy::primitives::U256>) = tokio::try_join!(
            self.token_first_trade_block(token),
            self.execute_instrumented("fetch_latest_token_price", async {
                let mut ex = self.pool.acquire().await?;
                Ok(
                    database::auction::fetch_latest_token_price(&mut ex, ByteArray(token.0.0))
                        .await
                        .map_err(anyhow::Error::from)?
                        .and_then(|price| big_decimal_to_u256(&price)),
                )
            })
        )?;

        Ok(TokenMetadata {
            first_trade_block,
            native_price,
        })
    }

    async fn token_first_trade_block(&self, token: &Address) -> Result<Option<u32>> {
        if let Some(block) = self.first_trade_blocks.get(token) {
            return Ok(Some(block));
        }
        let block = self
            .execute_instrumented("token_first_trade_block", async {
                let mut ex = self.pool.acquire().await?;
                database::trades::token_first_trade_block(&mut ex, ByteArray(token.0.0))
                    .await
                    .map_err(anyhow::Error::from)?
                    .map(u32::try_from)
                    .transpose()
                    .map_err(anyhow::Error::from)
            })
            .await?;
        if let Some(block) = block {
            self.first_trade_blocks.insert(*token, block);
        }
        Ok(block)
    }

    async fn execute_instrumented<F, T>(&self, label: &str, f: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        let timer = super::Metrics::get()
            .database_queries
            .with_label_values(&[label])
            .start_timer();

        let result = f.await?;

        timer.observe_duration();

        Ok(result)
    }
}

#[async_trait]
impl LimitOrderCounting for Postgres {
    async fn count(&self, owner: Address) -> Result<u64> {
        let _timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["count_limit_orders_by_owner"])
            .start_timer();

        let mut ex = self.pool.acquire().await?;
        Ok(database::orders::user_orders_with_quote(
            &mut ex,
            now_in_epoch_seconds().into(),
            &ByteArray(owner.0.0),
        )
        .await?
        .into_iter()
        .filter(|order_with_quote| {
            is_order_outside_market_price(
                &Amounts {
                    sell: big_decimal_to_u256(&order_with_quote.order_sell_amount).unwrap(),
                    buy: big_decimal_to_u256(&order_with_quote.order_buy_amount).unwrap(),
                    fee: alloy::primitives::U256::from(0),
                },
                &Amounts {
                    sell: big_decimal_to_u256(&order_with_quote.quote_sell_amount).unwrap(),
                    buy: big_decimal_to_u256(&order_with_quote.quote_buy_amount).unwrap(),
                    fee: FeeParameters {
                        gas_amount: order_with_quote.quote_gas_amount,
                        gas_price: order_with_quote.quote_gas_price,
                        sell_token_price: order_with_quote.quote_sell_token_price,
                    }
                    .fee(),
                },
                match order_with_quote.order_kind {
                    DbOrderKind::Buy => model::order::OrderKind::Buy,
                    DbOrderKind::Sell => model::order::OrderKind::Sell,
                },
            )
        })
        .count()
        .try_into()
        .unwrap())
    }
}

fn calculate_status(order: &FullOrder) -> OrderStatus {
    match order.kind {
        DbOrderKind::Buy => {
            if is_buy_order_filled(&order.buy_amount, &order.sum_buy) {
                return OrderStatus::Fulfilled;
            }
        }
        DbOrderKind::Sell => {
            if is_sell_order_filled(&order.sell_amount, &order.sum_sell, &order.sum_fee) {
                return OrderStatus::Fulfilled;
            }
        }
    }
    if order.invalidated {
        return OrderStatus::Cancelled;
    }
    if order.valid_to() < Utc::now().timestamp() {
        return OrderStatus::Expired;
    }
    if order.presignature_pending {
        return OrderStatus::PresignaturePending;
    }
    OrderStatus::Open
}

fn full_order_into_model_order(order: FullOrder) -> Result<Order> {
    full_order_with_quote_into_model_order(order, None)
}

/// If quote is provided, then it is used to extract quote metadata field value.
fn full_order_with_quote_into_model_order(
    order: FullOrder,
    quote: Option<&orders::Quote>,
) -> Result<Order> {
    let status = calculate_status(&order);
    let pre_interactions = extract_interactions(&order, database::orders::ExecutionTime::Pre)?;
    let post_interactions = extract_interactions(&order, database::orders::ExecutionTime::Post)?;
    let ethflow_data = if let Some((refund_tx, user_valid_to)) = order.ethflow_data {
        Some(EthflowData {
            user_valid_to,
            refund_tx_hash: refund_tx.map(|hash| B256::new(hash.0)),
        })
    } else {
        None
    };
    let onchain_user = order
        .onchain_user
        .map(|onchain_user| Address::new(onchain_user.0));
    let onchain_placement_error = onchain_order_placement_error_from(&order);
    let onchain_order_data = onchain_user.map(|onchain_user| OnchainOrderData {
        sender: onchain_user,
        placement_error: onchain_placement_error,
    });

    let metadata = OrderMetadata {
        creation_date: order.creation_timestamp,
        owner: Address::new(order.owner.0),
        uid: OrderUid(order.uid.0),
        available_balance: Default::default(),
        executed_buy_amount: big_decimal_to_big_uint(&order.sum_buy)
            .context("executed buy amount is not an unsigned integer")?,
        executed_sell_amount: big_decimal_to_big_uint(&order.sum_sell)
            .context("executed sell amount is not an unsigned integer")?,
        // Executed fee amounts and sell amounts before fees are capped by
        // order's fee and sell amounts, and thus can always fit in a `U256`
        // - as it is limited by the order format.
        executed_sell_amount_before_fees: big_decimal_to_u256(&(order.sum_sell - &order.sum_fee))
            .context(
            "executed sell amount before fees does not fit in a u256",
        )?,
        executed_fee_amount: big_decimal_to_u256(&order.sum_fee)
            .context("executed fee amount is not a valid u256")?,
        executed_fee: big_decimal_to_u256(&order.executed_fee)
            .context("executed fee is not a valid u256")?,
        executed_fee_token: Address::new(order.executed_fee_token.0),
        gas_cost: order
            .gas_cost
            .as_ref()
            .map(|cost| big_decimal_to_u256(cost).context("gas cost is not a valid u256"))
            .transpose()?,
        invalidated: order.invalidated,
        status,
        is_liquidity_order: order.is_liquidity_order,
        class: (),
        settlement_contract: Address::new(order.settlement_contract.0),
        ethflow_data,
        onchain_user,
        onchain_order_data,
        full_app_data: order
            .full_app_data
            .map(String::from_utf8)
            .transpose()
            .context("full app data isn't utf-8")?,
        valid_from: order
            .valid_from
            .map(u32::try_from)
            .transpose()
            .context("valid_from is not u32")?,
        fast_path: order.fast_path,
        wait_for_cow: order.wait_for_cow,
        quote: quote.map(order_quote_into_model).transpose()?,
    };
    let data = OrderData {
        sell_token: Address::new(order.sell_token.0),
        buy_token: Address::new(order.buy_token.0),
        receiver: eth_domain_types::Receiver::new(Address::new(order.receiver.0)),
        sell_amount: big_decimal_to_u256(&order.sell_amount).context("sell_amount is not U256")?,
        buy_amount: big_decimal_to_u256(&order.buy_amount).context("buy_amount is not U256")?,
        valid_to: order.valid_to.try_into().context("valid_to is not u32")?,
        app_data: AppDataHash(order.app_data.0),
        fee_amount: big_decimal_to_u256(&order.fee_amount).context("fee_amount is not U256")?,
        kind: order_kind_from(order.kind),
        partially_fillable: order.partially_fillable,
        sell_token_balance: sell_token_source_from(order.sell_token_balance),
        buy_token_balance: buy_token_destination_from(order.buy_token_balance),
    };
    let signing_scheme = signing_scheme_from(order.signing_scheme);
    let signature = Signature::from_bytes(signing_scheme, &order.signature)?;
    Ok(Order {
        metadata,
        data,
        signature,
        interactions: Interactions {
            pre: pre_interactions,
            post: post_interactions,
        },
    })
}

fn is_sell_order_filled(
    amount: &BigDecimal,
    executed_amount: &BigDecimal,
    executed_fee: &BigDecimal,
) -> bool {
    if executed_amount.is_zero() {
        return false;
    }
    let total_amount = executed_amount - executed_fee;
    total_amount == *amount
}

fn is_buy_order_filled(amount: &BigDecimal, executed_amount: &BigDecimal) -> bool {
    !executed_amount.is_zero() && *amount == *executed_amount
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy::primitives::Address,
        chrono::Duration,
        database::{
            byte_array::ByteArray,
            orders::{
                BuyTokenDestination as DbBuyTokenDestination,
                FullOrder,
                OrderKind as DbOrderKind,
                SellTokenSource as DbSellTokenSource,
                SigningScheme as DbSigningScheme,
            },
        },
        model::{
            interaction::InteractionData,
            order::{Order, OrderData, OrderMetadata, OrderStatus, OrderUid},
            signature::{Signature, SigningScheme},
        },
        shared::order_quoting::{Quote, QuoteData, QuoteMetadataV1},
        std::sync::atomic::{AtomicI64, Ordering},
    };

    #[test]
    fn order_status() {
        let valid_to_timestamp = Utc::now() + Duration::days(1);

        let order_row = || FullOrder {
            uid: ByteArray([0; 56]),
            owner: ByteArray([0; 20]),
            creation_timestamp: Utc::now(),
            sell_token: ByteArray([1; 20]),
            buy_token: ByteArray([2; 20]),
            sell_amount: BigDecimal::from(1),
            buy_amount: BigDecimal::from(1),
            valid_to: valid_to_timestamp.timestamp(),
            valid_from: None,
            fast_path: false,
            wait_for_cow: false,
            app_data: ByteArray([0; 32]),
            fee_amount: BigDecimal::default(),
            kind: DbOrderKind::Sell,
            is_liquidity_order: true,
            partially_fillable: true,
            signature: vec![0; 65],
            receiver: ByteArray([0; 20]),
            sum_sell: BigDecimal::default(),
            sum_buy: BigDecimal::default(),
            sum_fee: BigDecimal::default(),
            invalidated: false,
            signing_scheme: DbSigningScheme::Eip712,
            settlement_contract: ByteArray([0; 20]),
            sell_token_balance: DbSellTokenSource::External,
            buy_token_balance: DbBuyTokenDestination::Internal,
            presignature_pending: false,
            pre_interactions: Vec::new(),
            post_interactions: Vec::new(),
            ethflow_data: None,
            onchain_user: None,
            onchain_placement_error: None,
            executed_fee: Default::default(),
            executed_fee_token: ByteArray([1; 20]), // TODO surplus token
            full_app_data: Default::default(),
            gas_cost: None,
        };

        // Open - sell (filled - 0%)
        assert_eq!(calculate_status(&order_row()), OrderStatus::Open);

        // Open - sell (almost filled - 99.99%)
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Sell,
                sell_amount: BigDecimal::from(10_000),
                sum_sell: BigDecimal::from(9_999),
                ..order_row()
            }),
            OrderStatus::Open
        );

        // Open - with presignature
        assert_eq!(
            calculate_status(&FullOrder {
                signing_scheme: DbSigningScheme::PreSign,
                presignature_pending: false,
                ..order_row()
            }),
            OrderStatus::Open
        );

        // PresignaturePending - without presignature
        assert_eq!(
            calculate_status(&FullOrder {
                signing_scheme: DbSigningScheme::PreSign,
                presignature_pending: true,
                ..order_row()
            }),
            OrderStatus::PresignaturePending
        );

        // Filled - sell (filled - 100%)
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Sell,
                sell_amount: BigDecimal::from(2),
                sum_sell: BigDecimal::from(3),
                sum_fee: BigDecimal::from(1),
                ..order_row()
            }),
            OrderStatus::Fulfilled
        );

        // Open - buy (filled - 0%)
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Buy,
                buy_amount: BigDecimal::from(1),
                sum_buy: BigDecimal::from(0),
                ..order_row()
            }),
            OrderStatus::Open
        );

        // Open - buy (almost filled - 99.99%)
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Buy,
                buy_amount: BigDecimal::from(10_000),
                sum_buy: BigDecimal::from(9_999),
                ..order_row()
            }),
            OrderStatus::Open
        );

        // Filled - buy (filled - 100%)
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Buy,
                buy_amount: BigDecimal::from(1),
                sum_buy: BigDecimal::from(1),
                ..order_row()
            }),
            OrderStatus::Fulfilled
        );

        // Cancelled - no fills - sell
        assert_eq!(
            calculate_status(&FullOrder {
                invalidated: true,
                ..order_row()
            }),
            OrderStatus::Cancelled
        );

        // Cancelled - partial fill - sell
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Sell,
                sell_amount: BigDecimal::from(2),
                sum_sell: BigDecimal::from(1),
                sum_fee: BigDecimal::default(),
                invalidated: true,
                ..order_row()
            }),
            OrderStatus::Cancelled
        );

        // Cancelled - partial fill - buy
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Buy,
                buy_amount: BigDecimal::from(2),
                sum_buy: BigDecimal::from(1),
                invalidated: true,
                ..order_row()
            }),
            OrderStatus::Cancelled
        );

        // Expired - no fills
        let valid_to_yesterday = Utc::now() - Duration::days(1);

        assert_eq!(
            calculate_status(&FullOrder {
                invalidated: false,
                valid_to: valid_to_yesterday.timestamp(),
                ..order_row()
            }),
            OrderStatus::Expired
        );

        // Expired - partial fill - sell
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Sell,
                sell_amount: BigDecimal::from(2),
                sum_sell: BigDecimal::from(1),
                invalidated: false,
                valid_to: valid_to_yesterday.timestamp(),
                ..order_row()
            }),
            OrderStatus::Expired
        );

        // Expired - partial fill - buy
        assert_eq!(
            calculate_status(&FullOrder {
                kind: DbOrderKind::Buy,
                buy_amount: BigDecimal::from(2),
                sum_buy: BigDecimal::from(1),
                invalidated: false,
                valid_to: valid_to_yesterday.timestamp(),
                ..order_row()
            }),
            OrderStatus::Expired
        );

        // Expired - with pending presignature
        assert_eq!(
            calculate_status(&FullOrder {
                signing_scheme: DbSigningScheme::PreSign,
                invalidated: false,
                valid_to: valid_to_yesterday.timestamp(),
                presignature_pending: true,
                ..order_row()
            }),
            OrderStatus::Expired
        );

        // Expired - for ethflow orders
        assert_eq!(
            calculate_status(&FullOrder {
                invalidated: false,
                ethflow_data: Some((None, valid_to_yesterday.timestamp())),
                ..order_row()
            }),
            OrderStatus::Expired
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_replace_order() {
        let owner = Address::repeat_byte(0x77);

        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        let old_order = Order {
            data: OrderData {
                valid_to: u32::MAX,
                ..Default::default()
            },
            metadata: OrderMetadata {
                owner,
                uid: OrderUid([1; 56]),
                ..Default::default()
            },
            ..Default::default()
        };
        db.insert_order(&old_order, None).await.unwrap();

        let new_order = Order {
            data: OrderData {
                valid_to: u32::MAX,
                ..Default::default()
            },
            metadata: OrderMetadata {
                owner,
                uid: OrderUid([2; 56]),
                creation_date: Utc::now(),
                ..Default::default()
            },
            ..Default::default()
        };
        db.replace_order(&old_order.metadata.uid, &new_order, None)
            .await
            .unwrap();

        let order_statuses = db
            .user_orders(&owner, 0, None)
            .await
            .unwrap()
            .iter()
            .map(|order| (order.metadata.uid, order.metadata.status))
            .collect::<Vec<_>>();
        assert_eq!(
            order_statuses,
            vec![
                (new_order.metadata.uid, OrderStatus::Open),
                (old_order.metadata.uid, OrderStatus::Cancelled),
            ]
        );

        let (old_order_cancellation,): (Option<DateTime<Utc>>,) =
            sqlx::query_as("SELECT cancellation_timestamp FROM orders;")
                .bind(old_order.metadata.uid.0.as_ref())
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            old_order_cancellation.unwrap().timestamp_millis(),
            new_order.metadata.creation_date.timestamp_millis(),
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_replace_order_no_cancellation_on_error() {
        let owner = Address::repeat_byte(0x77);

        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        let old_order = Order {
            metadata: OrderMetadata {
                owner,
                uid: OrderUid([1; 56]),
                ..Default::default()
            },
            ..Default::default()
        };
        db.insert_order(&old_order, None).await.unwrap();

        let new_order = Order {
            metadata: OrderMetadata {
                owner,
                uid: OrderUid([2; 56]),
                creation_date: Utc::now(),
                ..Default::default()
            },
            ..Default::default()
        };
        db.insert_order(&new_order, None).await.unwrap();

        // Attempt to replace an old order with one that already exists should
        // fail.
        let err = db
            .replace_order(&old_order.metadata.uid, &new_order, None)
            .await
            .unwrap_err();
        assert!(matches!(err, InsertionError::DuplicatedRecord));

        // Old order cancellation status should remain unchanged.
        let (old_order_cancellation,): (Option<DateTime<Utc>>,) =
            sqlx::query_as("SELECT cancellation_timestamp FROM orders;")
                .bind(old_order.metadata.uid.0.as_ref())
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(old_order_cancellation, None);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_presignature_status() {
        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();
        let uid = OrderUid([0u8; 56]);
        let order = Order {
            data: OrderData {
                valid_to: u32::MAX,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid,
                ..Default::default()
            },
            signature: Signature::default_with(SigningScheme::PreSign),
            ..Default::default()
        };
        db.insert_order(&order, None).await.unwrap();

        let order_status = || async {
            db.single_order(&order.metadata.uid)
                .await
                .unwrap()
                .unwrap()
                .metadata
                .status
        };
        let block_number = AtomicI64::new(0);
        let insert_presignature = |signed: bool| {
            let db = db.clone();
            let block_number = &block_number;
            let owner = order.metadata.owner.as_slice();
            async move {
                sqlx::query(
                    "INSERT INTO presignature_events (block_number, log_index, owner, order_uid, \
                     signed) VALUES ($1, $2, $3, $4, $5)",
                )
                .bind(block_number.fetch_add(1, Ordering::SeqCst))
                .bind(0i64)
                .bind(owner)
                .bind(&uid.0[..])
                .bind(signed)
                .execute(&db.pool)
                .await
                .unwrap();
            }
        };

        // "presign" order with no signature events has pending status.
        assert_eq!(order_status().await, OrderStatus::PresignaturePending);

        // Inserting a presignature event changes the order status.
        insert_presignature(true).await;
        assert_eq!(order_status().await, OrderStatus::Open);

        // "unsigning" the presignature makes the signature pending again.
        insert_presignature(false).await;
        assert_eq!(order_status().await, OrderStatus::PresignaturePending);

        // Multiple "unsign" events keep the signature pending.
        insert_presignature(false).await;
        assert_eq!(order_status().await, OrderStatus::PresignaturePending);

        // Re-signing sets the status back to open.
        insert_presignature(true).await;
        assert_eq!(order_status().await, OrderStatus::Open);

        // Re-signing sets the status back to open.
        insert_presignature(true).await;
        assert_eq!(order_status().await, OrderStatus::Open);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_cancel_orders() {
        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        // Define some helper closures to make the test easier to read.
        let uid = |byte: u8| OrderUid([byte; 56]);
        let order = |byte: u8| Order {
            data: OrderData {
                valid_to: u32::MAX,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid: uid(byte),
                ..Default::default()
            },
            ..Default::default()
        };
        let order_status = |byte: u8| {
            let db = &db;
            let uid = &uid;
            async move {
                db.single_order(&uid(byte))
                    .await
                    .unwrap()
                    .unwrap()
                    .metadata
                    .status
            }
        };

        db.insert_order(&order(1), None).await.unwrap();
        db.insert_order(&order(2), None).await.unwrap();
        db.insert_order(&order(3), None).await.unwrap();

        assert_eq!(order_status(1).await, OrderStatus::Open);
        assert_eq!(order_status(2).await, OrderStatus::Open);
        assert_eq!(order_status(3).await, OrderStatus::Open);

        db.cancel_orders(vec![uid(1), uid(2)], Utc::now())
            .await
            .unwrap();

        assert_eq!(order_status(1).await, OrderStatus::Cancelled);
        assert_eq!(order_status(2).await, OrderStatus::Cancelled);
        assert_eq!(order_status(3).await, OrderStatus::Open);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_many_orders_single_connection_pool() {
        // `many_orders` must never hold a connection while waiting for another
        // one from the same pool. Otherwise concurrent requests can exhaust
        // the pool by each holding one connection and waiting for a second.
        let db = Postgres::try_new(
            "postgresql://",
            crate::database::Config {
                max_pool_size: 1,
                ..Default::default()
            },
        )
        .unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        let order = Order {
            data: OrderData {
                valid_to: u32::MAX,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid: OrderUid([1; 56]),
                ..Default::default()
            },
            ..Default::default()
        };
        db.insert_order(&order, None).await.unwrap();

        let orders = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            db.many_orders(&[order.metadata.uid, OrderUid([2; 56])]),
        )
        .await
        .expect("many_orders must complete with a single connection")
        .unwrap();

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].0, order.metadata.uid);
        assert_eq!(
            orders[0].1.as_ref().unwrap().metadata.uid,
            order.metadata.uid
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_insert_orders_with_interactions() {
        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        let interaction = |byte: u8| InteractionData {
            target: Address::from_slice(&[byte; 20]),
            value: alloy::primitives::U256::from(byte),
            call_data: vec![byte; byte as _],
        };

        let fee_parameters = FeeParameters {
            sell_token_price: 2.5,
            gas_amount: 0.01,
            gas_price: 0.003,
        };
        let quote = Quote {
            id: Some(5),
            sell_amount: alloy::primitives::U256::from(1),
            buy_amount: alloy::primitives::U256::from(2),
            fee_amount: fee_parameters.fee(),
            data: QuoteData {
                fee_parameters,
                ..Default::default()
            },
        };

        let uid = OrderUid([0x42; 56]);
        let order = Order {
            data: OrderData {
                valid_to: 0,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid,
                quote: Some(quote.try_to_model_order_quote().unwrap()),
                status: OrderStatus::Expired,
                ..Default::default()
            },
            interactions: Interactions {
                pre: vec![interaction(1), interaction(2), interaction(3)],
                post: vec![interaction(4), interaction(5)],
            },
            ..Default::default()
        };

        db.insert_order(&order, None).await.unwrap();

        let single_order = db.single_order(&uid).await.unwrap().unwrap();
        assert_eq!(
            single_order.metadata.quote,
            Some(quote.try_to_model_order_quote().unwrap())
        );
        assert_eq!(single_order, order);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_insert_orders_with_interactions_and_verified() {
        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        let quote = Quote {
            id: Some(5),
            sell_amount: alloy::primitives::U256::from(1),
            buy_amount: alloy::primitives::U256::from(2),
            data: QuoteData {
                verified: true,
                metadata: QuoteMetadataV1 {
                    interactions: vec![
                        InteractionData {
                            target: Address::from_slice(&[1; 20]),
                            value: alloy::primitives::U256::from(100),
                            call_data: vec![1, 20],
                        },
                        InteractionData {
                            target: Address::from_slice(&[2; 20]),
                            value: alloy::primitives::U256::from(10),
                            call_data: vec![2, 20],
                        },
                    ],
                    pre_interactions: vec![InteractionData {
                        target: Address::from_slice(&[3; 20]),
                        value: alloy::primitives::U256::from(30),
                        call_data: vec![3, 20],
                    }],
                    jit_orders: vec![],
                }
                .into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let uid = OrderUid([0x42; 56]);
        let order = Order {
            data: OrderData {
                valid_to: 0,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid,
                quote: Some(quote.try_to_model_order_quote().unwrap()),
                status: OrderStatus::Expired,
                ..Default::default()
            },
            ..Default::default()
        };

        db.insert_order(&order, None).await.unwrap();

        let single_order = db.single_order(&uid).await.unwrap().unwrap();

        assert_eq!(
            single_order.metadata.quote,
            Some(quote.try_to_model_order_quote().unwrap())
        );
        assert_eq!(single_order, order);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_token_metadata_caches_first_trade_block() {
        let db = Postgres::try_new("postgresql://", Default::default()).unwrap();
        database::clear_DANGER(&db.pool).await.unwrap();

        let token = Address::repeat_byte(1);
        let metadata = db.token_metadata(&token).await.unwrap();
        assert_eq!(metadata.first_trade_block, None);

        let order = Order {
            data: OrderData {
                sell_token: token,
                ..Default::default()
            },
            metadata: OrderMetadata {
                uid: OrderUid([1; 56]),
                ..Default::default()
            },
            ..Default::default()
        };
        db.insert_order(&order, None).await.unwrap();
        let mut ex = db.pool.acquire().await.unwrap();
        database::events::insert_trade(
            &mut ex,
            &database::events::EventIndex {
                block_number: 5,
                log_index: 0,
            },
            &database::events::Trade {
                order_uid: ByteArray(order.metadata.uid.0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let metadata = db.token_metadata(&token).await.unwrap();
        assert_eq!(metadata.first_trade_block, Some(5));

        // After the clear, only the cache has the block.
        database::clear_DANGER(&db.pool).await.unwrap();
        let metadata = db.token_metadata(&token).await.unwrap();
        assert_eq!(metadata.first_trade_block, Some(5));
    }
}
