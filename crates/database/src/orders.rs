use {
    crate::{
        Address,
        AppId,
        OrderUid,
        TransactionHash,
        onchain_broadcasted_orders::OnchainOrderPlacementError,
        order_events::{OrderEvent, OrderEventLabel, insert_order_event},
    },
    futures::stream::BoxStream,
    sqlx::{
        PgConnection,
        QueryBuilder,
        types::{
            BigDecimal,
            chrono::{DateTime, Utc},
        },
    },
    tracing::instrument,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "OrderKind")]
#[sqlx(rename_all = "lowercase")]
pub enum OrderKind {
    #[default]
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "SigningScheme")]
#[sqlx(rename_all = "lowercase")]
pub enum SigningScheme {
    #[default]
    Eip712,
    EthSign,
    Eip1271,
    PreSign,
}

/// Source from which the sellAmount should be drawn upon order fulfilment
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "SellTokenSource")]
#[sqlx(rename_all = "lowercase")]
pub enum SellTokenSource {
    /// Direct ERC20 allowances to the Vault relayer contract
    #[default]
    Erc20,
    /// ERC20 allowances to the Vault with GPv2 relayer approval
    Internal,
    /// Internal balances to the Vault with GPv2 relayer approval
    External,
}

/// Destination for which the buyAmount should be transferred to order's
/// receiver to upon fulfilment
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "BuyTokenDestination")]
#[sqlx(rename_all = "lowercase")]
pub enum BuyTokenDestination {
    /// Pay trade proceeds as an ERC20 token transfer
    #[default]
    Erc20,
    /// Pay trade proceeds as a Vault internal balance transfer
    Internal,
}

/// One row in the `orders` table.
#[derive(Clone, Debug, Default, Eq, PartialEq, sqlx::FromRow)]
pub struct Order {
    pub uid: OrderUid,
    pub owner: Address,
    pub creation_timestamp: DateTime<Utc>,
    pub sell_token: Address,
    pub buy_token: Address,
    pub receiver: Address,
    pub sell_amount: BigDecimal,
    pub buy_amount: BigDecimal,
    pub valid_to: i64,
    pub app_data: AppId,
    pub fee_amount: BigDecimal,
    pub kind: OrderKind,
    pub partially_fillable: bool,
    pub signature: Vec<u8>,
    pub signing_scheme: SigningScheme,
    pub settlement_contract: Address,
    pub sell_token_balance: SellTokenSource,
    pub buy_token_balance: BuyTokenDestination,
    pub cancellation_timestamp: Option<DateTime<Utc>>,
    pub valid_from: Option<i64>,
    /// Set from the order's `enableFastPath` app-data flag at placement.
    /// The autopilot's fast-path handler owns `valid_from` once this is
    /// `true`; `false` orders never go through that pipeline.
    pub fast_path: bool,
    /// Set from the order's `enableWaitForCow` app-data flag at placement.
    /// The autopilot owns `valid_from` once this is `true`: it sets it to the
    /// canonical batch the order joins.
    pub wait_for_cow: bool,
}

#[instrument(skip_all)]
pub async fn insert_orders_and_ignore_conflicts(
    ex: &mut PgConnection,
    orders: &[Order],
) -> Result<(), sqlx::Error> {
    for order in orders {
        let inserted = insert_order_and_ignore_conflicts(ex, order).await?;
        // Only insert order_event if the order was actually inserted
        if inserted {
            insert_order_event(
                ex,
                &OrderEvent {
                    label: OrderEventLabel::Created,
                    timestamp: order.creation_timestamp,
                    order_uid: order.uid,
                    reason: None,
                },
            )
            .await?;
        }
    }
    Ok(())
}

const INSERT_ORDER_QUERY: &str = r#"
INSERT INTO orders (
    uid,
    owner,
    creation_timestamp,
    sell_token,
    buy_token,
    receiver,
    sell_amount,
    buy_amount,
    valid_to,
    app_data,
    fee_amount,
    kind,
    partially_fillable,
    signature,
    signing_scheme,
    settlement_contract,
    sell_token_balance,
    buy_token_balance,
    cancellation_timestamp,
    true_valid_to,
    valid_from,
    fast_path,
    wait_for_cow
)
VALUES (
    $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19,
    -- Ethflow orders are inserted with valid_to set to u32::MAX. Their true validity is stored in
    -- the ethflow_orders table.
    -- If there already exists an Ethflow order with the same uid, take smaller of the two valid_to values
    CASE
        WHEN $20 = 4294967295 THEN  -- u32::MAX
            COALESCE((SELECT valid_to FROM ethflow_orders WHERE uid = $1), $20)
        ELSE
            $20
    END,
    $21,
    $22,
    $23
)
    "#;

#[instrument(skip_all)]
pub async fn insert_order_and_ignore_conflicts(
    ex: &mut PgConnection,
    order: &Order,
) -> Result<bool, sqlx::Error> {
    // To be used only for the ethflow contract order placement, where reorgs
    // force us to update orders
    // Since each order has a unique UID even after a reorg onchain placed
    // orders have the same data. Hence, we can disregard any conflicts.
    const QUERY: &str = const_format::concatcp!(INSERT_ORDER_QUERY, "ON CONFLICT (uid) DO NOTHING");
    insert_order_execute_sqlx(QUERY, ex, order).await
}

async fn insert_order_execute_sqlx(
    query_str: &str,
    ex: &mut PgConnection,
    order: &Order,
) -> Result<bool, sqlx::Error> {
    sqlx::query(query_str)
        .bind(order.uid)
        .bind(order.owner)
        .bind(order.creation_timestamp)
        .bind(order.sell_token)
        .bind(order.buy_token)
        .bind(order.receiver)
        .bind(&order.sell_amount)
        .bind(&order.buy_amount)
        .bind(order.valid_to)
        .bind(order.app_data)
        .bind(&order.fee_amount)
        .bind(order.kind)
        .bind(order.partially_fillable)
        .bind(order.signature.as_slice())
        .bind(order.signing_scheme)
        .bind(order.settlement_contract)
        .bind(order.sell_token_balance)
        .bind(order.buy_token_balance)
        .bind(order.cancellation_timestamp)
        // true_valid_to takes the same value as valid_to when inserting an order
        .bind(order.valid_to)
        .bind(order.valid_from)
        .bind(order.fast_path)
        .bind(order.wait_for_cow)
        .execute(ex)
        .await
        .map(|result| result.rows_affected() > 0)
}

#[instrument(skip_all)]
pub async fn insert_order(ex: &mut PgConnection, order: &Order) -> Result<(), sqlx::Error> {
    insert_order_execute_sqlx(INSERT_ORDER_QUERY, ex, order).await?;
    Ok(())
}

#[instrument(skip_all)]
pub async fn read_order(
    ex: &mut PgConnection,
    id: &OrderUid,
) -> Result<Option<Order>, sqlx::Error> {
    // Explicit column list (instead of `SELECT *`) so we can COALESCE the
    // nullable `receiver` column into the zero address — matching the other
    // read paths and keeping legacy NULL rows decodable.
    const QUERY: &str = r#"
SELECT uid, owner, creation_timestamp, sell_token, buy_token,
    COALESCE(receiver, '\x0000000000000000000000000000000000000000'::bytea) AS receiver,
    sell_amount, buy_amount, valid_to, app_data, fee_amount, kind,
    partially_fillable, signature, signing_scheme, settlement_contract,
    sell_token_balance, buy_token_balance, cancellation_timestamp,
    valid_from, fast_path, wait_for_cow
FROM orders
WHERE uid = $1
    "#;
    sqlx::query_as(QUERY).bind(id).fetch_optional(ex).await
}

/// Sets `valid_from` on the given order. The autopilot's fast-path
/// handler is the sole writer once `orders.fast_path = true`: either
/// `now()` (feature disabled or limit-price check failed) or
/// `now + exclusivity` (fast-path settle about to be attempted).
#[instrument(skip_all)]
pub async fn set_valid_from(
    ex: &mut PgConnection,
    uid: &OrderUid,
    valid_from: u32,
) -> Result<(), sqlx::Error> {
    const QUERY: &str = "UPDATE orders SET valid_from = $2 WHERE uid = $1";
    sqlx::query(QUERY)
        .bind(uid)
        .bind(valid_from as i64)
        .execute(ex)
        .await?;
    Ok(())
}

/// Flushes any fast-path orders whose `valid_from` was never populated
/// by setting them to `now`. Called on autopilot startup: notifications
/// for orders placed while the process was down are gone, and by the
/// time the process comes back the intended exclusivity window has
/// long since elapsed anyway — running the full fast-path against a
/// stale quote would just settle against moved on-chain prices. This
/// lets those orders enter the very next regular auction. The partial
/// index `orders_fast_path` narrows the scan to the (small) fast-path
/// slice; the `valid_from IS NULL` filter runs on that subset.
///
/// Returns the number of rows that were updated (for observability).
#[instrument(skip_all)]
pub async fn flush_pending_fast_path_backlog(
    ex: &mut PgConnection,
    now: u32,
) -> Result<u64, sqlx::Error> {
    const QUERY: &str = "UPDATE orders SET valid_from = $1 WHERE fast_path AND valid_from IS NULL";
    let result = sqlx::query(QUERY).bind(now as i64).execute(ex).await?;
    Ok(result.rows_affected())
}

/// Sets `valid_from` of every wait-for-CoW order that doesn't have one yet,
/// which is when the order may first enter an auction. Each order's
/// `valid_from` is written only once. The partial index
/// `orders_wait_for_cow_pending` covers exactly the rows this updates.
///
/// Returns the number of rows that were updated.
#[instrument(skip_all)]
pub async fn set_valid_from_of_pending_wait_for_cow_orders(
    ex: &mut PgConnection,
    valid_from: u32,
) -> Result<u64, sqlx::Error> {
    const QUERY: &str =
        "UPDATE orders SET valid_from = $1 WHERE wait_for_cow AND valid_from IS NULL";
    let result = sqlx::query(QUERY)
        .bind(i64::from(valid_from))
        .execute(ex)
        .await?;
    Ok(result.rows_affected())
}

pub fn is_duplicate_record_error(err: &sqlx::Error) -> bool {
    if let sqlx::Error::Database(db_err) = &err
        && let Some(code) = db_err.code()
    {
        return code.as_ref() == "23505";
    }
    false
}

/// Time during the `settle()` call when an interaction should be executed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "ExecutionTime")]
#[sqlx(rename_all = "lowercase")]
pub enum ExecutionTime {
    /// Interaction that gets executed before sell tokens get transferred from
    /// user to settlement contract.
    #[default]
    Pre,
    /// Interaction that gets executed after buy tokens got sent from the
    /// settlement contract to the user.
    Post,
}

/// One row in the `interactions` table.
#[derive(Clone, Debug, Default, Eq, PartialEq, sqlx::FromRow)]
pub struct Interaction {
    pub target: Address,
    pub value: BigDecimal,
    pub data: Vec<u8>,
    pub index: i32,
    pub execution: ExecutionTime,
}

#[instrument(skip_all)]
pub async fn insert_interactions(
    ex: &mut PgConnection,
    order: &OrderUid,
    interactions: &[Interaction],
) -> Result<(), sqlx::Error> {
    for interaction in interactions {
        insert_interaction(ex, order, interaction).await?;
    }
    Ok(())
}

#[instrument(skip_all)]
pub async fn insert_interaction(
    ex: &mut PgConnection,
    order: &OrderUid,
    interaction: &Interaction,
) -> Result<(), sqlx::Error> {
    const QUERY: &str = r#"
INSERT INTO interactions (
    order_uid,
    index,
    target,
    value,
    data,
    execution
)
VALUES ($1, $2, $3, $4, $5, $6)
    "#;
    sqlx::query(QUERY)
        .bind(order)
        .bind(interaction.index)
        .bind(interaction.target)
        .bind(&interaction.value)
        .bind(&interaction.data)
        .bind(interaction.execution)
        .execute(ex)
        .await?;
    Ok(())
}

#[instrument(skip_all)]
pub async fn insert_or_overwrite_interactions(
    ex: &mut PgConnection,
    uid_and_interaction: &[(OrderUid, Interaction)],
) -> Result<(), sqlx::Error> {
    for (order_uid, interaction) in uid_and_interaction.iter() {
        insert_or_overwrite_interaction(ex, interaction, order_uid).await?;
    }
    Ok(())
}

#[instrument(skip_all)]
pub async fn insert_or_overwrite_interaction(
    ex: &mut PgConnection,
    interaction: &Interaction,
    order_uid: &OrderUid,
) -> Result<(), sqlx::Error> {
    const QUERY: &str = r#"
INSERT INTO interactions (
    order_uid,
    index,
    target,
    value,
    data,
    execution
)
VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT (order_uid, index, execution) DO UPDATE
SET target = $3,
value = $4, data = $5
    "#;
    sqlx::query(QUERY)
        .bind(order_uid)
        .bind(interaction.index)
        .bind(interaction.target)
        .bind(&interaction.value)
        .bind(&interaction.data)
        .bind(interaction.execution)
        .execute(ex)
        .await?;
    Ok(())
}

/// One row in the `order_quotes` table.
#[derive(Clone, Default, Debug, PartialEq, sqlx::FromRow)]
pub struct Quote {
    pub order_uid: OrderUid,
    pub gas_amount: f64,
    pub gas_price: f64,
    pub sell_token_price: f64,
    pub sell_amount: BigDecimal,
    pub buy_amount: BigDecimal,
    pub solver: Address,
    pub verified: bool,
    pub metadata: serde_json::Value,
    pub quote_id: Option<crate::quotes::QuoteId>,
}

#[instrument(skip_all)]
pub async fn insert_quotes(ex: &mut PgConnection, quotes: &[Quote]) -> Result<(), sqlx::Error> {
    for quote in quotes {
        insert_quote_and_update_on_conflict(ex, quote).await?;
    }
    Ok(())
}

const INSERT_ORDER_QUOTES_QUERY: &str = r#"
INSERT INTO order_quotes (
    order_uid,
    gas_amount,
    gas_price,
    sell_token_price,
    sell_amount,
    buy_amount,
    solver,
    verified,
    metadata,
    quote_id
)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#;

#[instrument(skip_all)]
pub async fn insert_quote_and_update_on_conflict(
    ex: &mut PgConnection,
    quote: &Quote,
) -> Result<(), sqlx::Error> {
    /// For ethflow orders, due to reorgs, different orders
    /// might be inserted with the same uid. Hence, we need
    /// to update quote entries in the database on conflicts
    const QUERY: &str = const_format::concatcp!(
        INSERT_ORDER_QUOTES_QUERY,
        " ON CONFLICT (order_uid) DO UPDATE
SET gas_amount = $2, gas_price = $3,
sell_token_price = $4, sell_amount = $5,
buy_amount = $6, verified = $8, metadata = $9,
quote_id = $10
    "
    );
    sqlx::query(QUERY)
        .bind(quote.order_uid)
        .bind(quote.gas_amount)
        .bind(quote.gas_price)
        .bind(quote.sell_token_price)
        .bind(&quote.sell_amount)
        .bind(&quote.buy_amount)
        .bind(quote.solver)
        .bind(quote.verified)
        .bind(&quote.metadata)
        .bind(quote.quote_id)
        .execute(ex)
        .await?;
    Ok(())
}

#[instrument(skip_all)]
pub async fn insert_quote(ex: &mut PgConnection, quote: &Quote) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_ORDER_QUOTES_QUERY)
        .bind(quote.order_uid)
        .bind(quote.gas_amount)
        .bind(quote.gas_price)
        .bind(quote.sell_token_price)
        .bind(&quote.sell_amount)
        .bind(&quote.buy_amount)
        .bind(quote.solver)
        .bind(quote.verified)
        .bind(&quote.metadata)
        .bind(quote.quote_id)
        .execute(ex)
        .await?;
    Ok(())
}

#[instrument(skip_all)]
pub async fn read_quote(
    ex: &mut PgConnection,
    id: &OrderUid,
) -> Result<Option<Quote>, sqlx::Error> {
    let query = r#"
SELECT * FROM order_quotes
WHERE order_uid = $1
"#;
    sqlx::query_as(query).bind(id).fetch_optional(ex).await
}

#[instrument(skip_all)]
pub async fn read_quotes(
    ex: &mut sqlx::PgConnection,
    order_ids: &[OrderUid],
) -> Result<Vec<Quote>, sqlx::Error> {
    if order_ids.is_empty() {
        return Ok(vec![]);
    }

    let mut query_builder = QueryBuilder::new("SELECT * FROM order_quotes WHERE order_uid IN (");

    let mut separated = query_builder.separated(", ");
    for value_type in order_ids {
        separated.push_bind(value_type);
    }
    separated.push_unseparated(") ");

    let query = query_builder.build_query_as();
    query.fetch_all(ex).await
}

#[instrument(skip_all)]
pub async fn cancel_order(
    ex: &mut PgConnection,
    order_uid: &OrderUid,
    timestamp: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    // We do not overwrite previously cancelled orders,
    // but this query does allow the user to soft cancel
    // an order that has already been invalidated on-chain.
    const QUERY: &str = r#"
UPDATE orders
SET cancellation_timestamp = $1
WHERE uid = $2
AND cancellation_timestamp IS NULL
    "#;
    sqlx::query(QUERY)
        .bind(timestamp)
        .bind(order_uid.0.as_ref())
        .execute(ex)
        .await
        .map(|_| ())
}

/// Interactions are read as arrays of their fields: target, value, data.
/// This is done as sqlx does not support reading arrays of more complicated
/// types than just one field. The pre_ and post_interaction's data of
/// target, value and data are composed to an array of interactions later.
pub type RawInteraction = (Address, BigDecimal, Vec<u8>);

/// Order with extra information from other tables. Has all the information
/// needed to construct a model::Order.
#[derive(Debug, sqlx::FromRow)]
pub struct FullOrder {
    pub uid: OrderUid,
    pub owner: Address,
    pub creation_timestamp: DateTime<Utc>,
    pub sell_token: Address,
    pub buy_token: Address,
    pub sell_amount: BigDecimal,
    pub buy_amount: BigDecimal,
    pub valid_to: i64,
    /// Earliest time (unix seconds) the order may enter a batch auction.
    pub valid_from: Option<i64>,
    /// Whether the caller asked for fast-path treatment. See
    /// `Order::fast_path` for the write path.
    pub fast_path: bool,
    /// Whether the caller asked for the wait-for-CoW execution mode. See
    /// `Order::wait_for_cow` for the write path.
    pub wait_for_cow: bool,
    pub app_data: AppId,
    pub fee_amount: BigDecimal,
    pub kind: OrderKind,
    /// Whether this is a JIT order provided by a solver rather than a user
    /// order. JIT orders trade at their limit price and never receive surplus.
    pub is_liquidity_order: bool,
    pub partially_fillable: bool,
    pub signature: Vec<u8>,
    pub sum_sell: BigDecimal,
    pub sum_buy: BigDecimal,
    pub sum_fee: BigDecimal,
    pub invalidated: bool,
    pub receiver: Address,
    pub signing_scheme: SigningScheme,
    pub settlement_contract: Address,
    pub sell_token_balance: SellTokenSource,
    pub buy_token_balance: BuyTokenDestination,
    pub presignature_pending: bool,
    pub pre_interactions: Vec<RawInteraction>,
    pub post_interactions: Vec<RawInteraction>,
    pub ethflow_data: Option<(Option<TransactionHash>, i64)>,
    pub onchain_user: Option<Address>,
    pub onchain_placement_error: Option<OnchainOrderPlacementError>,
    pub executed_fee: BigDecimal,
    pub executed_fee_token: Address,
    pub full_app_data: Option<Vec<u8>>,
    /// Share of its settlements' gas costs in native token wei, summed across
    /// fills. `None` unless it has fills and every fill's cost is known.
    pub gas_cost: Option<BigDecimal>,
}

impl FullOrder {
    pub fn valid_to(&self) -> i64 {
        if let Some((_, valid_to)) = self.ethflow_data {
            // For ethflow orders, we always return the user valid_to,
            // as the Eip1271 valid to is u32::max
            return valid_to;
        }
        self.valid_to
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct FullOrderWithQuote {
    #[sqlx(flatten)]
    pub full_order: FullOrder,
    pub quote_buy_amount: Option<BigDecimal>,
    pub quote_sell_amount: Option<BigDecimal>,
    pub quote_gas_amount: Option<f64>,
    pub quote_gas_price: Option<f64>,
    pub quote_sell_token_price: Option<f64>,
    pub quote_verified: Option<bool>,
    pub quote_metadata: Option<serde_json::Value>,
    pub solver: Option<Address>,
    pub quote_id: Option<crate::quotes::QuoteId>,
}

impl FullOrderWithQuote {
    pub fn into_order_and_quote(self) -> (FullOrder, Option<Quote>) {
        let quote = match (
            self.quote_buy_amount,
            self.quote_sell_amount,
            self.quote_gas_amount,
            self.quote_gas_price,
            self.quote_sell_token_price,
            self.quote_verified,
            self.quote_metadata,
            self.solver,
        ) {
            (
                Some(buy_amount),
                Some(sell_amount),
                Some(gas_amount),
                Some(gas_price),
                Some(sell_token_price),
                Some(verified),
                Some(metadata),
                Some(solver),
            ) => Some(Quote {
                order_uid: self.full_order.uid,
                gas_amount,
                gas_price,
                sell_token_price,
                sell_amount,
                buy_amount,
                solver,
                verified,
                metadata,
                quote_id: self.quote_id,
            }),
            _ => None,
        };
        (self.full_order, quote)
    }
}

// When querying orders we have several specialized use cases working with their
// own filtering, ordering, indexes. The parts that are shared between all
// queries are defined here so they can be reused.
//
// It might feel more natural to use aggregate, joins and group by to calculate
// trade data and invalidations. The problem with that is that it makes the
// query inefficient when we wish to limit or order the selected orders because
// postgres is unable to understand the query well enough. For example if we
// want to select orders ordered by creation timestamp on which there is an
// index with offset and limit then the group by causes postgres to not use the
// index for the ordering. So it will select orders, aggregate them with trades
// grouped by uid, sort by timestamp and only then apply the limit. Instead we
// would like to apply the limit first and only then aggregate but I
// could not get this to happen without writing the query using sub queries. A
// similar situation is discussed in https://dba.stackexchange.com/questions/88988/postgres-error-column-must-appear-in-the-group-by-clause-or-be-used-in-an-aggre .
//
// To analyze queries take a look at https://www.postgresql.org/docs/13/using-explain.html . I also
// find it useful to
// SET enable_seqscan = false;
// SET enable_nestloop = false;
// to get a better idea of what indexes postgres *could* use even if it decides
// that with the current amount of data this wouldn't be better.
pub const SELECT: &str = r#"
o.uid, o.owner, o.creation_timestamp, o.sell_token, o.buy_token, o.sell_amount, o.buy_amount,
o.valid_to, o.valid_from, o.fast_path, o.wait_for_cow, o.app_data, o.fee_amount, o.kind, o.partially_fillable, o.signature,
COALESCE(o.receiver, '\x0000000000000000000000000000000000000000'::bytea) AS receiver, o.signing_scheme, o.settlement_contract, o.sell_token_balance, o.buy_token_balance,
FALSE AS is_liquidity_order,
(SELECT COALESCE(SUM(t.buy_amount), 0) FROM trades t WHERE t.order_uid = o.uid) AS sum_buy,
(SELECT COALESCE(SUM(t.sell_amount), 0) FROM trades t WHERE t.order_uid = o.uid) AS sum_sell,
(SELECT COALESCE(SUM(t.fee_amount), 0) FROM trades t WHERE t.order_uid = o.uid) AS sum_fee,
(o.cancellation_timestamp IS NOT NULL OR
    (SELECT COUNT(*) FROM invalidations WHERE invalidations.order_uid = o.uid) > 0 OR
    (SELECT COUNT(*) FROM onchain_order_invalidations onchain_c where onchain_c.uid = o.uid limit 1) > 0
) AS invalidated,
(o.signing_scheme = 'presign' AND COALESCE((
    SELECT (NOT p.signed) as unsigned
    FROM presignature_events p
    WHERE o.uid = p.order_uid
    ORDER BY p.block_number DESC, p.log_index DESC
    LIMIT 1
), true)) AS presignature_pending,
array(Select (p.target, p.value, p.data) from interactions p where p.order_uid = o.uid and p.execution = 'pre' order by p.index) as pre_interactions,
array(Select (p.target, p.value, p.data) from interactions p where p.order_uid = o.uid and p.execution = 'post' order by p.index) as post_interactions,
(SELECT (tx_hash, eth_o.valid_to) from ethflow_orders eth_o
    left join ethflow_refunds on ethflow_refunds.order_uid=eth_o.uid
    where eth_o.uid = o.uid limit 1) as ethflow_data,
(SELECT onchain_o.sender from onchain_placed_orders onchain_o where onchain_o.uid = o.uid limit 1) as onchain_user,
(SELECT onchain_o.placement_error from onchain_placed_orders onchain_o where onchain_o.uid = o.uid limit 1) as onchain_placement_error,
COALESCE((SELECT SUM(executed_fee) FROM order_execution oe WHERE oe.order_uid = o.uid), 0) as executed_fee,
COALESCE((SELECT executed_fee_token FROM order_execution oe WHERE oe.order_uid = o.uid LIMIT 1), o.sell_token) as executed_fee_token, -- TODO surplus token
(SELECT full_app_data FROM app_data ad WHERE o.app_data = ad.contract_app_data LIMIT 1) as full_app_data,
(SELECT CASE WHEN COUNT(*) = COUNT(t.gas_cost) THEN SUM(t.gas_cost) END FROM trades t WHERE t.order_uid = o.uid) as gas_cost
"#;

pub const FROM: &str = "orders o";
const FULL_ORDER_WITH_QUOTE: &str = const_format::concatcp!(
    "SELECT ",
    SELECT,
    ", o_quotes.sell_amount as quote_sell_amount",
    ", o_quotes.buy_amount as quote_buy_amount",
    ", o_quotes.gas_amount as quote_gas_amount",
    ", o_quotes.gas_price as quote_gas_price",
    ", o_quotes.sell_token_price as quote_sell_token_price",
    ", o_quotes.verified as quote_verified",
    ", o_quotes.metadata as quote_metadata",
    ", o_quotes.solver as solver",
    ", o_quotes.quote_id as quote_id",
    " FROM ",
    FROM,
    " LEFT JOIN order_quotes o_quotes ON o.uid = o_quotes.order_uid",
);

#[instrument(skip_all)]
pub async fn single_full_order_with_quote(
    ex: &mut PgConnection,
    uid: &OrderUid,
) -> Result<Option<FullOrderWithQuote>, sqlx::Error> {
    #[rustfmt::skip]
    const QUERY: &str = const_format::concatcp!(
        FULL_ORDER_WITH_QUOTE,
        " WHERE o.uid = $1"
    );
    sqlx::query_as(QUERY).bind(uid).fetch_optional(ex).await
}

#[instrument(skip_all)]
pub async fn many_full_orders_with_quotes<'a>(
    ex: &'a mut PgConnection,
    order_ids: &'a [OrderUid],
) -> Result<Vec<FullOrderWithQuote>, sqlx::Error> {
    const QUERY: &str = const_format::concatcp!(FULL_ORDER_WITH_QUOTE, " WHERE o.uid = ANY($1)");
    sqlx::query_as(QUERY).bind(order_ids).fetch_all(ex).await
}

// Partial query for getting the log indices of events of a single settlement.
//
// This will fail if we ever have multiple settlements in the same transaction
// because this WITH query will return multiple rows. If we ever want to do
// this, a tx hash is no longer enough to uniquely identify a settlement so the
// "orders for tx hash" route needs to change in some way like taking block
// number and log index directly.
pub const SETTLEMENT_LOG_INDICES: &str = r#"
WITH
    -- The log index in this query is the log index from the settlement event, which comes after the trade events.
    settlement AS (
        SELECT block_number, log_index
        FROM settlements
        WHERE tx_hash = $1
    ),
    -- The log index in this query is the log index of the settlement event from the previous (lower log index) settlement in the same transaction or 0 if there is no previous settlement.
    previous_settlement AS (
        SELECT COALESCE(MAX(log_index), 0) AS low
        FROM settlements
        WHERE
            block_number = (SELECT block_number FROM settlement) AND
            log_index < (SELECT log_index FROM settlement)
    )
"#;

#[instrument(skip_all)]
pub fn full_orders_in_tx<'a>(
    ex: &'a mut PgConnection,
    tx_hash: &'a TransactionHash,
) -> BoxStream<'a, Result<FullOrder, sqlx::Error>> {
    const QUERY: &str = const_format::formatcp!(
        r#"
{SETTLEMENT_LOG_INDICES}
SELECT {SELECT}
FROM {FROM}
JOIN trades t ON t.order_uid = o.uid
WHERE
    t.block_number = (SELECT block_number FROM settlement) AND
    -- BETWEEN is inclusive
    t.log_index BETWEEN (SELECT * from previous_settlement) AND (SELECT log_index FROM settlement)
;"#
    );
    sqlx::query_as(QUERY).bind(tx_hash).fetch(ex)
}

/// Uses the conditions from OPEN_ORDERS and checks the fok limit orders have
/// surplus fee.
/// cleanup: fok limit orders should be allowed to not have surplus fee
#[instrument(skip_all)]
pub fn solvable_orders(
    ex: &mut PgConnection,
    min_valid_to: i64,
    now: i64,
) -> BoxStream<'_, Result<FullOrder, sqlx::Error>> {
    /// The base solvable orders query used in specialized queries. Parametrized
    /// by valid_to.
    ///
    /// Excludes orders for the following conditions:
    /// - valid_to is in the past
    /// - fully executed
    /// - cancelled on chain
    /// - cancelled through API
    /// - pending pre-signature
    /// - ethflow specific invalidation conditions
    const OPEN_ORDERS: &str = r#"
    WITH live_orders AS MATERIALIZED (
        SELECT o.*, ta.sum_buy, ta.sum_sell, ta.sum_fee
        FROM   orders o
        -- One index lookup per order. Postgres overestimates how many orders
        -- are live, so for a plain join it reads the whole index on `trades`.
        CROSS JOIN LATERAL (
            SELECT SUM(t.buy_amount) AS sum_buy,
                SUM(t.sell_amount) AS sum_sell,
                SUM(t.fee_amount) AS sum_fee
            FROM trades t
            WHERE t.order_uid = o.uid
        ) ta
        WHERE  o.cancellation_timestamp IS NULL
            AND o.true_valid_to >= $1
            AND (o.valid_from IS NULL OR o.valid_from <= $2)
            -- Fast-path orders wait for the autopilot's fast-path handler
            -- to populate `valid_from` (either `now()` for fallthrough or
            -- `now + exclusivity` for a real fast-path settle attempt).
            -- Until then they must not enter a regular auction. This runs
            -- as a post-filter — the surrounding predicates already
            -- narrow the row set enough that the `orders_fast_path`
            -- index isn't the planner's pick here.
            AND NOT (o.fast_path AND o.valid_from IS NULL)
            -- Wait-for-CoW orders wait for the autopilot to set `valid_from`
            -- to the canonical batch they join.
            AND NOT (o.wait_for_cow AND o.valid_from IS NULL)
            AND NOT EXISTS (SELECT 1 FROM invalidations i WHERE i.order_uid = o.uid)
            AND NOT EXISTS (SELECT 1 FROM onchain_order_invalidations oi WHERE oi.uid = o.uid)
            AND NOT EXISTS (SELECT 1 FROM onchain_placed_orders op WHERE op.uid = o.uid AND op.placement_error IS NOT NULL)
            AND NOT EXISTS (SELECT 1 FROM ethflow_refunds r WHERE r.order_uid = o.uid)
            AND ((o.kind = 'sell' AND COALESCE(ta.sum_sell, 0) < o.sell_amount) OR
                 (o.kind = 'buy'  AND COALESCE(ta.sum_buy, 0)  < o.buy_amount))
    )
    SELECT
        lo.uid,
        lo.owner,
        lo.creation_timestamp,
        lo.sell_token,
        lo.buy_token,
        lo.sell_amount,
        lo.buy_amount,
        lo.valid_to,
        lo.valid_from,
        lo.fast_path,
        lo.wait_for_cow,
        lo.app_data,
        lo.fee_amount,
        lo.kind,
        lo.partially_fillable,
        lo.signature,
        COALESCE(lo.receiver, '\x0000000000000000000000000000000000000000'::bytea) AS receiver,
        lo.signing_scheme,
        lo.settlement_contract,
        lo.sell_token_balance,
        lo.buy_token_balance,
        FALSE AS is_liquidity_order,
        lo.true_valid_to,

        COALESCE(lo.sum_buy, 0) AS sum_buy,
        COALESCE(lo.sum_sell, 0) AS sum_sell,
        COALESCE(lo.sum_fee, 0) AS sum_fee,
        false AS invalidated,
        (lo.signing_scheme = 'presign' AND COALESCE(pe.unsigned, TRUE)) AS presignature_pending,
        ARRAY(
                SELECT (p.target, p.value, p.data)
                FROM   interactions p
                WHERE  p.order_uid = lo.uid AND p.execution = 'pre'
                ORDER  BY p.index
        ) AS pre_interactions,
        ARRAY(
                SELECT (p.target, p.value, p.data)
                FROM   interactions p
                WHERE  p.order_uid = lo.uid AND p.execution = 'post'
                ORDER  BY p.index
        ) AS post_interactions,
        ed.ethflow_data,
        opo.onchain_user,
        NULL AS onchain_placement_error,
        COALESCE(fee_agg.executed_fee,0)        AS executed_fee,
        COALESCE(fee_agg.executed_fee_token, lo.sell_token) AS executed_fee_token,
        ad.full_app_data,
        NULL::numeric AS gas_cost
    FROM live_orders lo
    LEFT JOIN LATERAL (
        SELECT NOT signed AS unsigned
        FROM   presignature_events
        WHERE  order_uid = lo.uid
        ORDER  BY block_number DESC, log_index DESC
        LIMIT  1
        ) pe ON TRUE
    LEFT JOIN LATERAL (
        SELECT sender AS onchain_user
        FROM   onchain_placed_orders
        WHERE  uid = lo.uid
        ORDER  BY block_number DESC
        LIMIT  1
        ) opo ON TRUE
    LEFT JOIN LATERAL (
        SELECT ROW(tx_hash, eo.valid_to) AS ethflow_data
        FROM   ethflow_orders  eo
        LEFT JOIN ethflow_refunds r ON r.order_uid = eo.uid
        WHERE  eo.uid = lo.uid
        ) ed ON TRUE
    LEFT JOIN LATERAL (
        SELECT SUM(executed_fee) AS executed_fee,
               (ARRAY_AGG(executed_fee_token))[1] AS executed_fee_token
        FROM   order_execution
        -- Orders without trades have no fees to look up.
        WHERE  order_uid = lo.uid AND lo.sum_sell IS NOT NULL
    ) fee_agg ON TRUE
    LEFT JOIN app_data ad ON ad.contract_app_data = lo.app_data
    "#;

    sqlx::query_as(OPEN_ORDERS)
        .bind(min_valid_to)
        .bind(now)
        .fetch(ex)
}

#[instrument(skip_all)]
pub fn open_orders_by_time_or_uids<'a>(
    ex: &'a mut PgConnection,
    uids: &'a [OrderUid],
    after_timestamp: DateTime<Utc>,
    now: i64,
) -> BoxStream<'a, Result<FullOrder, sqlx::Error>> {
    // Optimized version using the OPEN_ORDERS pattern with CTEs and LATERAL
    // joins.
    //
    // `selected_orders` has two branches:
    // - Branch 1: the usual "changed since $1" set (created/cancelled since the
    //   checkpoint, or explicitly requested by uid), gated by `valid_from <=
    //   now`.
    // - Branch 2: re-selects orders whose `valid_from` crossed since $1.
    //   Becoming valid is not a DB write, so branch 1 never sees them. It also
    //   skips orders that already expired (`true_valid_to < now`), so an order
    //   with an empty window (`valid_from >= valid_to`) or one that already
    //   closed is not picked up again.
    #[rustfmt::skip]
    const QUERY: &str = r#"
WITH selected_orders AS (
    SELECT o.*
    FROM   orders o
    WHERE (
            (o.creation_timestamp > $1 OR o.cancellation_timestamp > $1 OR o.uid = ANY($2))
            AND (o.valid_from IS NULL OR o.valid_from <= $3)
            -- Pending fast-path orders (autopilot handler hasn't written
            -- `valid_from` yet) must not enter a regular auction; the
            -- crossing branch below already excludes them because it
            -- requires `valid_from IS NOT NULL`. The same holds for
            -- wait-for-CoW orders without their canonical batch.
            AND NOT (o.fast_path AND o.valid_from IS NULL)
            AND NOT (o.wait_for_cow AND o.valid_from IS NULL)
          )
       OR (o.valid_from IS NOT NULL
            AND o.valid_from >  EXTRACT(EPOCH FROM $1)::bigint
            AND o.valid_from <= $3
            AND o.true_valid_to >= $3)
),
trades_agg AS (
     SELECT t.order_uid,
            SUM(t.buy_amount) AS sum_buy,
            SUM(t.sell_amount) AS sum_sell,
            SUM(t.fee_amount) AS sum_fee
     FROM trades t
     JOIN selected_orders so ON so.uid = t.order_uid
     GROUP BY t.order_uid
)
SELECT
    so.uid,
    so.owner,
    so.creation_timestamp,
    so.sell_token,
    so.buy_token,
    so.sell_amount,
    so.buy_amount,
    so.valid_to,
    so.valid_from,
    so.fast_path,
    so.wait_for_cow,
    so.app_data,
    so.fee_amount,
    so.kind,
    so.partially_fillable,
    so.signature,
    COALESCE(so.receiver, '\x0000000000000000000000000000000000000000'::bytea) AS receiver,
    so.signing_scheme,
    so.settlement_contract,
    so.sell_token_balance,
    so.buy_token_balance,
    FALSE AS is_liquidity_order,
    so.true_valid_to,

    COALESCE(ta.sum_buy, 0) AS sum_buy,
    COALESCE(ta.sum_sell, 0) AS sum_sell,
    COALESCE(ta.sum_fee, 0) AS sum_fee,
    (so.cancellation_timestamp IS NOT NULL OR
        EXISTS (SELECT 1 FROM invalidations WHERE order_uid = so.uid) OR
        EXISTS (SELECT 1 FROM onchain_order_invalidations WHERE uid = so.uid)
    ) AS invalidated,
    (so.signing_scheme = 'presign' AND COALESCE(pe.unsigned, TRUE)) AS presignature_pending,
    ARRAY(
            SELECT (p.target, p.value, p.data)
            FROM   interactions p
            WHERE  p.order_uid = so.uid AND p.execution = 'pre'
            ORDER  BY p.index
    ) AS pre_interactions,
    ARRAY(
            SELECT (p.target, p.value, p.data)
            FROM   interactions p
            WHERE  p.order_uid = so.uid AND p.execution = 'post'
            ORDER  BY p.index
    ) AS post_interactions,
    ed.ethflow_data,
    opo.onchain_user,
    opo.onchain_placement_error,
    COALESCE(fee_agg.executed_fee,0)        AS executed_fee,
    COALESCE(fee_agg.executed_fee_token, so.sell_token) AS executed_fee_token,
    ad.full_app_data,
    NULL::numeric AS gas_cost
FROM selected_orders so
LEFT JOIN LATERAL (
    SELECT NOT signed AS unsigned
    FROM   presignature_events
    WHERE  order_uid = so.uid
    ORDER  BY block_number DESC, log_index DESC
    LIMIT  1
    ) pe ON TRUE
LEFT JOIN LATERAL (
    SELECT sender AS onchain_user,
           placement_error AS onchain_placement_error
    FROM   onchain_placed_orders
    WHERE  uid = so.uid
    ORDER  BY block_number DESC
    LIMIT  1
    ) opo ON TRUE
LEFT JOIN LATERAL (
    SELECT ROW(tx_hash, eo.valid_to) AS ethflow_data
    FROM   ethflow_orders  eo
    LEFT JOIN ethflow_refunds r ON r.order_uid = eo.uid
    WHERE  eo.uid = so.uid
    ) ed ON TRUE
LEFT JOIN LATERAL (
    SELECT SUM(executed_fee) AS executed_fee,
           (ARRAY_AGG(executed_fee_token))[1] AS executed_fee_token
    FROM   order_execution
    WHERE  order_uid = so.uid
) fee_agg ON TRUE
LEFT JOIN app_data ad ON ad.contract_app_data = so.app_data
LEFT JOIN trades_agg ta ON  ta.order_uid = so.uid
"#;

    sqlx::query_as(QUERY)
        .bind(after_timestamp)
        .bind(uids)
        .bind(now)
        .fetch(ex)
}

#[instrument(skip_all)]
pub async fn latest_settlement_block(ex: &mut PgConnection) -> Result<i64, sqlx::Error> {
    const QUERY: &str = r#"
SELECT COALESCE(MAX(block_number), 0)
FROM settlements
    "#;
    sqlx::query_scalar(QUERY).fetch_one(ex).await
}

#[derive(Debug, sqlx::FromRow)]
pub struct OrderWithQuote {
    pub order_buy_amount: BigDecimal,
    pub order_sell_amount: BigDecimal,
    pub order_kind: OrderKind,
    pub quote_buy_amount: BigDecimal,
    pub quote_sell_amount: BigDecimal,
    pub quote_gas_amount: f64,
    pub quote_gas_price: f64,
    pub quote_sell_token_price: f64,
}

#[instrument(skip_all)]
pub async fn user_orders_with_quote(
    ex: &mut PgConnection,
    min_valid_to: i64,
    owner: &Address,
) -> Result<Vec<OrderWithQuote>, sqlx::Error> {
    // Optimized version following the same pattern as OPEN_ORDERS
    const QUERY: &str = r#"
    WITH live_orders AS (
        SELECT o.*
        FROM   orders o
        WHERE  o.cancellation_timestamp IS NULL
            AND o.true_valid_to >= $1
            AND NOT EXISTS (SELECT 1 FROM ethflow_refunds r WHERE r.order_uid = o.uid)
            AND NOT EXISTS (SELECT 1 FROM invalidations i WHERE i.order_uid = o.uid)
            AND NOT EXISTS (SELECT 1 FROM onchain_order_invalidations oi WHERE oi.uid = o.uid)
            AND NOT EXISTS (SELECT 1 FROM onchain_placed_orders op WHERE op.uid = o.uid AND op.placement_error IS NOT NULL)
            AND NOT EXISTS (SELECT 1 FROM ethflow_refunds r WHERE r.order_uid = o.uid)
            AND  o.owner = $2
    )
    SELECT
        o_quotes.sell_amount  AS quote_sell_amount,
        lo.sell_amount        AS order_sell_amount,
        o_quotes.buy_amount   AS quote_buy_amount,
        lo.buy_amount         AS order_buy_amount,
        lo.kind               AS order_kind,
        o_quotes.gas_amount   AS quote_gas_amount,
        o_quotes.gas_price    AS quote_gas_price,
        o_quotes.sell_token_price AS quote_sell_token_price
    FROM live_orders lo
    INNER JOIN order_quotes o_quotes ON lo.uid = o_quotes.order_uid
    WHERE (
        lo.kind = 'sell'
        AND COALESCE((SELECT SUM(sell_amount) FROM trades WHERE order_uid = lo.uid), 0) < lo.sell_amount
    ) OR (
        lo.kind = 'buy'
        AND COALESCE((SELECT SUM(buy_amount) FROM trades WHERE order_uid = lo.uid), 0) < lo.buy_amount
    );
    "#;
    sqlx::query_as::<_, OrderWithQuote>(QUERY)
        .bind(min_valid_to)
        .bind(owner)
        .fetch_all(ex)
        .await
}

#[instrument(skip_all)]
pub async fn updated_order_uids_after(
    ex: &mut PgConnection,
    after_block: i64,
) -> Result<Vec<OrderUid>, sqlx::Error> {
    const QUERY: &str = r#"
SELECT DISTINCT order_uid FROM (
    SELECT order_uid FROM trades WHERE block_number > $1
    UNION
    SELECT order_uid FROM order_execution WHERE block_number > $1
    UNION
    SELECT order_uid FROM invalidations WHERE block_number > $1
    UNION
    SELECT uid AS order_uid FROM onchain_order_invalidations WHERE block_number > $1
    UNION
    SELECT uid AS order_uid FROM onchain_placed_orders WHERE block_number > $1
    UNION
    SELECT order_uid FROM ethflow_refunds WHERE block_number > $1
    UNION
    SELECT order_uid FROM presignature_events WHERE block_number > $1
) AS updated_orders
"#;

    sqlx::query_as(QUERY).bind(after_block).fetch_all(ex).await
}

#[derive(Debug, sqlx::FromRow)]
pub struct InteractionIndices {
    pub next_pre_interaction_index: i32,
    pub next_post_interaction_index: i32,
}

#[instrument(skip_all)]
pub async fn next_free_interaction_indices(
    db: &mut PgConnection,
    order: OrderUid,
) -> sqlx::Result<InteractionIndices> {
    const QUERY: &str = r#"
SELECT
  COALESCE(MAX(index) FILTER (WHERE execution = 'pre'), -1) + 1 AS next_pre_interaction_index,
  COALESCE(MAX(index) FILTER (WHERE execution = 'post'), -1) + 1 AS next_post_interaction_index
FROM interactions
WHERE order_uid = $1
"#;
    sqlx::query_as(QUERY).bind(order).fetch_one(db).await
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            PgTransaction,
            byte_array::ByteArray,
            ethflow_orders::{
                EthOrderPlacement,
                Refund,
                insert_or_overwrite_ethflow_order,
                insert_refund_tx_hash,
            },
            events::{Event, EventIndex, Invalidation, PreSignature, Settlement, Trade},
            onchain_broadcasted_orders::{OnchainOrderPlacement, insert_onchain_order},
            onchain_invalidations::insert_onchain_invalidation,
            order_execution::Asset,
        },
        bigdecimal::num_bigint::{BigInt, ToBigInt},
        chrono::{Duration, TimeZone, Utc},
        futures::{StreamExt, TryStreamExt},
        maplit::hashset,
        sqlx::Connection,
        std::collections::HashSet,
    };

    async fn read_order_interactions(
        ex: &mut PgConnection,
        id: &OrderUid,
        execution: ExecutionTime,
    ) -> Result<Vec<Interaction>, sqlx::Error> {
        const QUERY: &str = r#"
    SELECT * FROM interactions
    WHERE order_uid = $1
    AND execution = $2
    ORDER BY index
        "#;
        sqlx::query_as(QUERY)
            .bind(id)
            .bind(execution)
            .fetch_all(ex)
            .await
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();
        let order_ = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert_eq!(order, order_);

        let full_order = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;

        assert_eq!(order.uid, full_order.uid);
        assert_eq!(order.owner, full_order.owner);
        assert_eq!(order.creation_timestamp, full_order.creation_timestamp);
        assert_eq!(order.sell_token, full_order.sell_token);
        assert_eq!(order.buy_token, full_order.buy_token);
        assert_eq!(order.sell_amount, full_order.sell_amount);
        assert_eq!(order.buy_amount, full_order.buy_amount);
        assert_eq!(order.valid_to, full_order.valid_to);
        assert_eq!(order.app_data, full_order.app_data);
        assert_eq!(order.fee_amount, full_order.fee_amount);
        assert_eq!(order.kind, full_order.kind);
        assert_eq!(order.partially_fillable, full_order.partially_fillable);
        assert_eq!(order.signature, full_order.signature);
        assert_eq!(order.receiver, full_order.receiver);
        assert_eq!(order.signing_scheme, full_order.signing_scheme);
        assert_eq!(order.settlement_contract, full_order.settlement_contract);
        assert_eq!(order.sell_token_balance, full_order.sell_token_balance);
        assert_eq!(order.buy_token_balance, full_order.buy_token_balance);
        // Never filled, so it has no gas cost rather than one of zero.
        assert_eq!(full_order.gas_cost, None);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_roundtrip_with_function_irgnoring_duplications() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        let inserted = insert_order_and_ignore_conflicts(&mut db, &order)
            .await
            .unwrap();
        assert!(inserted); // First insert should succeed
        let order_ = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert_eq!(order, order_);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_onchain_user_order_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        let sender = ByteArray([3u8; 20]);
        insert_onchain_order(
            &mut db,
            &EventIndex::default(),
            &OnchainOrderPlacement {
                order_uid: OrderUid::default(),
                sender,
                placement_error: None,
            },
        )
        .await
        .unwrap();
        insert_order(&mut db, &order).await.unwrap();
        let order_ = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(Some(sender), order_.onchain_user);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_ethflow_data_order_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        let user_valid_to = 4i64;
        insert_or_overwrite_ethflow_order(
            &mut db,
            &EthOrderPlacement {
                uid: OrderUid::default(),
                valid_to: user_valid_to,
            },
        )
        .await
        .unwrap();
        insert_order(&mut db, &order).await.unwrap();
        insert_refund_tx_hash(
            &mut db,
            &Refund {
                order_uid: order.uid,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let order_ = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(
            Some((Some(Default::default()), user_valid_to)),
            order_.ethflow_data
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_roundtrip_post_interactions() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        insert_order(&mut db, &order).await.unwrap();
        let post_interaction_0 = Interaction {
            execution: ExecutionTime::Post,
            ..Default::default()
        };
        let post_interaction_1 = Interaction {
            target: ByteArray([1; 20]),
            value: BigDecimal::new(10.into(), 1),
            data: vec![0u8, 1u8],
            index: 1,
            execution: ExecutionTime::Post,
        };
        insert_interaction(&mut db, &order.uid, &post_interaction_0)
            .await
            .unwrap();
        insert_or_overwrite_interaction(&mut db, &post_interaction_1, &order.uid)
            .await
            .unwrap();
        let order_ = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(
            vec![ByteArray::default(), ByteArray([1; 20])],
            order_
                .post_interactions
                .clone()
                .into_iter()
                .map(|v| v.0)
                .collect::<Vec<ByteArray<20>>>(),
        );
        assert_eq!(
            vec![BigDecimal::default(), BigDecimal::new(10.into(), 1)],
            order_
                .post_interactions
                .clone()
                .into_iter()
                .map(|v| v.1)
                .collect::<Vec<BigDecimal>>()
        );
        assert_eq!(
            vec![vec![], vec![0u8, 1u8]],
            order_
                .post_interactions
                .into_iter()
                .map(|v| v.2)
                .collect::<Vec<Vec<u8>>>()
        );
        let post_interactions = read_order_interactions(&mut db, &order.uid, ExecutionTime::Post)
            .await
            .unwrap();
        assert_eq!(*post_interactions.first().unwrap(), post_interaction_0);
        assert_eq!(*post_interactions.get(1).unwrap(), post_interaction_1);

        let post_interaction_overwrite_0 = Interaction {
            target: ByteArray([2; 20]),
            value: BigDecimal::new(100.into(), 1),
            data: vec![0u8, 2u8],
            index: 0,
            execution: ExecutionTime::Post,
        };
        let post_interaction_overwrite_1 = Interaction {
            index: 1,
            ..post_interaction_overwrite_0.clone()
        };
        insert_or_overwrite_interaction(&mut db, &post_interaction_overwrite_0, &order.uid)
            .await
            .unwrap();
        let post_interactions = read_order_interactions(&mut db, &order.uid, ExecutionTime::Post)
            .await
            .unwrap();
        assert_eq!(
            *post_interactions.first().unwrap(),
            post_interaction_overwrite_0
        );
        assert_eq!(*post_interactions.get(1).unwrap(), post_interaction_1);

        // Duplicate key!
        assert!(
            insert_interaction(&mut db, &order.uid, &post_interaction_overwrite_1)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_roundtrip_pre_interactions() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        insert_order(&mut db, &order).await.unwrap();
        let pre_interaction_0 = Interaction::default();
        let pre_interaction_1 = Interaction {
            target: ByteArray([1; 20]),
            value: BigDecimal::new(10.into(), 1),
            data: vec![0u8, 1u8],
            index: 1,
            execution: ExecutionTime::Pre,
        };
        insert_interaction(&mut db, &order.uid, &pre_interaction_0)
            .await
            .unwrap();
        insert_or_overwrite_interaction(&mut db, &pre_interaction_1, &order.uid)
            .await
            .unwrap();
        let order_ = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(
            vec![ByteArray::default(), ByteArray([1; 20])],
            order_
                .pre_interactions
                .clone()
                .into_iter()
                .map(|v| v.0)
                .collect::<Vec<ByteArray<20>>>(),
        );
        assert_eq!(
            vec![BigDecimal::default(), BigDecimal::new(10.into(), 1)],
            order_
                .pre_interactions
                .clone()
                .into_iter()
                .map(|v| v.1)
                .collect::<Vec<BigDecimal>>()
        );
        assert_eq!(
            vec![vec![], vec![0u8, 1u8]],
            order_
                .pre_interactions
                .into_iter()
                .map(|v| v.2)
                .collect::<Vec<Vec<u8>>>()
        );
        let pre_interactions = read_order_interactions(&mut db, &order.uid, ExecutionTime::Pre)
            .await
            .unwrap();
        assert_eq!(*pre_interactions.first().unwrap(), pre_interaction_0);
        assert_eq!(*pre_interactions.get(1).unwrap(), pre_interaction_1);

        let pre_interaction_overwrite_0 = Interaction {
            target: ByteArray([2; 20]),
            value: BigDecimal::new(100.into(), 1),
            data: vec![0u8, 2u8],
            index: 0,
            execution: ExecutionTime::Pre,
        };
        let pre_interaction_overwrite_1 = Interaction {
            index: 1,
            ..pre_interaction_overwrite_0.clone()
        };
        insert_or_overwrite_interaction(&mut db, &pre_interaction_overwrite_0, &order.uid)
            .await
            .unwrap();
        let pre_interactions = read_order_interactions(&mut db, &order.uid, ExecutionTime::Pre)
            .await
            .unwrap();
        assert_eq!(
            *pre_interactions.first().unwrap(),
            pre_interaction_overwrite_0
        );
        assert_eq!(*pre_interactions.get(1).unwrap(), pre_interaction_1);

        // Duplicate key!
        assert!(
            insert_interaction(&mut db, &order.uid, &pre_interaction_overwrite_1)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_insert_same_order_twice_fails() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        insert_order(&mut db, &order).await.unwrap();
        let err = insert_order(&mut db, &order).await.unwrap_err();
        assert!(is_duplicate_record_error(&err));
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_insert_same_order_twice_results_in_only_one_order() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        insert_order(&mut db, &order).await.unwrap();
        let inserted = insert_order_and_ignore_conflicts(&mut db, &order)
            .await
            .unwrap();
        assert!(!inserted); // Second insert should be skipped due to conflict
        let order_ = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert_eq!(order, order_);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_insert_orders_and_ignore_conflicts_ignores_the_conflict() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        insert_orders_and_ignore_conflicts(&mut db, vec![order.clone()].as_slice())
            .await
            .unwrap();
        insert_orders_and_ignore_conflicts(&mut db, vec![order].as_slice())
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_insert_orders_and_ignore_conflicts_does_not_create_duplicate_events() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();

        // First insert should create both order and event
        insert_orders_and_ignore_conflicts(&mut db, vec![order.clone()].as_slice())
            .await
            .unwrap();

        // Count events after first insert
        let event_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM order_events WHERE order_uid = $1")
                .bind(order.uid)
                .fetch_one(&mut *db)
                .await
                .unwrap();
        assert_eq!(
            event_count, 1,
            "First insert should create exactly one event"
        );

        // Second insert should be skipped (conflict) and should NOT create
        // another event
        insert_orders_and_ignore_conflicts(&mut db, vec![order.clone()].as_slice())
            .await
            .unwrap();

        // Count events after second insert - should still be 1
        let event_count_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM order_events WHERE order_uid = $1")
                .bind(order.uid)
                .fetch_one(&mut *db)
                .await
                .unwrap();
        assert_eq!(
            event_count_after, 1,
            "Second insert should NOT create a duplicate event"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_quote_roundtrip_updating_on_conflict() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let quote = Quote {
            order_uid: Default::default(),
            gas_amount: 1.,
            gas_price: 2.,
            sell_token_price: 3.,
            sell_amount: 4.into(),
            buy_amount: 5.into(),
            solver: ByteArray([1; 20]),
            verified: false,
            metadata: Default::default(),

            quote_id: None,
        };
        insert_quote(&mut db, &quote).await.unwrap();
        insert_quote_and_update_on_conflict(&mut db, &quote)
            .await
            .unwrap();
        let quote_ = read_quote(&mut db, &quote.order_uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(quote, quote_);
        let mut quote2 = quote.clone();
        quote2.gas_amount = 2.0;
        insert_quote_and_update_on_conflict(&mut db, &quote2)
            .await
            .unwrap();
        let quote_ = read_quote(&mut db, &quote.order_uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(quote2, quote_);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_read_quotes_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        for i in 0..10 {
            let quote = Quote {
                order_uid: ByteArray([i; 56]),
                ..Default::default()
            };
            insert_quote(&mut db, &quote).await.unwrap();
        }
        let quote_ids = (0..20) // add some non-existing ids
            .map(|i| ByteArray([i; 56]))
            .collect::<Vec<_>>();

        let quotes = read_quotes(&mut db, &quote_ids).await.unwrap();

        assert_eq!(quotes.len(), 10);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_quote_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let metadata: serde_json::Value = serde_json::from_str(
            r#"{ "version":"1.0", "interactions": [ {
            "target": "0x0102030405060708091011121314151617181920",
            "value": "1",
            "callData": "0x0A0B0C102030"
            },{
            "target": "0xFF02030405060708091011121314151617181920",
            "value": "2",
            "callData": "0xFF0B0C102030"
            }]
        }"#,
        )
        .unwrap();

        let quote = Quote {
            order_uid: Default::default(),
            gas_amount: 1.,
            gas_price: 2.,
            sell_token_price: 3.,
            sell_amount: 4.into(),
            buy_amount: 5.into(),
            solver: ByteArray([1; 20]),
            verified: true,
            metadata,

            quote_id: None,
        };
        insert_quote(&mut db, &quote).await.unwrap();
        let quote_ = read_quote(&mut db, &quote.order_uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(quote, quote_);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_with_quote_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let full_order = Order::default();
        insert_order(&mut db, &full_order).await.unwrap();
        let quote = Quote {
            order_uid: Default::default(),
            gas_amount: 1.,
            gas_price: 2.,
            sell_token_price: 3.,
            sell_amount: 4.into(),
            buy_amount: 5.into(),
            solver: ByteArray([1; 20]),
            verified: false,
            metadata: Default::default(),

            quote_id: None,
        };
        insert_quote(&mut db, &quote).await.unwrap();
        let order_with_quote = single_full_order_with_quote(&mut db, &quote.order_uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(order_with_quote.quote_buy_amount.unwrap(), quote.buy_amount);
        assert_eq!(
            order_with_quote.quote_sell_amount.unwrap(),
            quote.sell_amount
        );
        assert_eq!(order_with_quote.quote_gas_amount.unwrap(), quote.gas_amount);
        assert_eq!(order_with_quote.quote_gas_price.unwrap(), quote.gas_price);
        assert_eq!(
            order_with_quote.quote_sell_token_price.unwrap(),
            quote.sell_token_price
        );
        assert_eq!(order_with_quote.full_order.uid, full_order.uid);
        assert_eq!(order_with_quote.full_order.owner, full_order.owner);
        assert_eq!(
            order_with_quote.full_order.creation_timestamp,
            full_order.creation_timestamp
        );
        assert_eq!(
            order_with_quote.full_order.sell_token,
            full_order.sell_token
        );
        assert_eq!(order_with_quote.full_order.buy_token, full_order.buy_token);
        assert_eq!(
            order_with_quote.full_order.sell_amount,
            full_order.sell_amount
        );
        assert_eq!(
            order_with_quote.full_order.buy_amount,
            full_order.buy_amount
        );
        assert_eq!(order_with_quote.full_order.valid_to, full_order.valid_to);
        assert_eq!(order_with_quote.full_order.app_data, full_order.app_data);
        assert_eq!(
            order_with_quote.full_order.fee_amount,
            full_order.fee_amount
        );
        assert_eq!(order_with_quote.full_order.kind, full_order.kind);
        assert_eq!(
            order_with_quote.full_order.partially_fillable,
            full_order.partially_fillable
        );
        assert_eq!(order_with_quote.full_order.signature, full_order.signature);
        assert_eq!(order_with_quote.full_order.receiver, full_order.receiver);
        assert_eq!(
            order_with_quote.full_order.signing_scheme,
            full_order.signing_scheme
        );
        assert_eq!(
            order_with_quote.full_order.settlement_contract,
            full_order.settlement_contract
        );
        assert_eq!(
            order_with_quote.full_order.sell_token_balance,
            full_order.sell_token_balance
        );
        assert_eq!(
            order_with_quote.full_order.buy_token_balance,
            full_order.buy_token_balance
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_cancel_order() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order::default();
        insert_order(&mut db, &order).await.unwrap();
        let order = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert!(order.cancellation_timestamp.is_none());

        let time = Utc.timestamp_opt(1234567890, 0).unwrap();
        cancel_order(&mut db, &order.uid, time).await.unwrap();
        let order = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert_eq!(time, order.cancellation_timestamp.unwrap());

        // Cancel again and verify that cancellation timestamp was not changed.
        let irrelevant_time = Utc.timestamp_opt(1234564319, 1_000_000_000).unwrap();
        assert_ne!(irrelevant_time, time);
        cancel_order(&mut db, &order.uid, time).await.unwrap();
        let order = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert_eq!(time, order.cancellation_timestamp.unwrap());
    }

    // In the schema we set the type of executed amounts in individual events to
    // a 78 decimal digit number. Summing over multiple events could
    // overflow this because the smart contract only guarantees that the
    // filled amount (which amount that is depends on order type) does not
    // overflow a U256. This test shows that postgres does not error if this
    // happens because inside the SUM the number can have more digits. In
    // particular:
    // - `executed_buy_amount` may overflow after repeated buys (since there is
    //   no upper bound)
    // - `executed_sell_amount` (with fees) may overflow since the total fits
    //   into a `U512`.
    #[tokio::test]
    #[ignore]
    async fn postgres_summed_executed_amount_does_not_overflow() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            kind: OrderKind::Sell,
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();

        let u256_max: BigInt = BigInt::from(2).pow(256) - 1;
        let sell_amount_before_fees: BigInt = u256_max.clone() / 16;
        let fee_amount: BigInt = u256_max.clone() / 16;
        let sell_amount_including_fee: BigInt =
            sell_amount_before_fees.clone() + fee_amount.clone();
        for i in 0..16 {
            crate::events::append(
                &mut db,
                &[(
                    EventIndex {
                        block_number: i,
                        log_index: 0,
                    },
                    Event::Trade(Trade {
                        order_uid: order.uid,
                        sell_amount_including_fee: sell_amount_including_fee.clone().into(),
                        buy_amount: u256_max.clone().into(),
                        fee_amount: fee_amount.clone().into(),
                    }),
                )],
            )
            .await
            .unwrap();
        }

        let order = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;

        let expected_sell_amount_including_fees: BigInt = sell_amount_including_fee * 16;
        assert!(expected_sell_amount_including_fees > u256_max);
        let expected_sell_amount_before_fees: BigInt = sell_amount_before_fees * 16;
        let expected_buy_amount: BigInt = u256_max * 16;
        assert!(expected_buy_amount.to_string().len() > 78);
        let expected_fee_amount: BigInt = fee_amount * 16;

        assert_eq!(
            order.sum_sell.to_bigint().unwrap(),
            expected_sell_amount_including_fees
        );
        assert_eq!(
            (order.sum_sell - order.sum_fee.clone())
                .to_bigint()
                .unwrap(),
            expected_sell_amount_before_fees
        );
        assert_eq!(order.sum_buy.to_bigint().unwrap(), expected_buy_amount);
        assert_eq!(order.sum_fee.to_bigint().unwrap(), expected_fee_amount);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_solvable_presign_orders() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            sell_amount: 1.into(),
            buy_amount: 1.into(),
            signing_scheme: SigningScheme::PreSign,
            creation_timestamp: Utc::now(),
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();

        async fn get_full_order(ex: &mut PgConnection) -> Option<FullOrder> {
            // now = i64::MAX so valid_from never gates these orders.
            solvable_orders(ex, 0, i64::MAX)
                .next()
                .await
                .transpose()
                .unwrap()
        }

        async fn pre_signature_event(
            ex: &mut PgTransaction<'_>,
            block_number: i64,
            owner: Address,
            order_uid: OrderUid,
            signed: bool,
        ) {
            let events = [(
                EventIndex {
                    block_number,
                    log_index: 0,
                },
                Event::PreSignature(PreSignature {
                    owner,
                    order_uid,
                    signed,
                }),
            )];
            crate::events::append(ex, &events).await.unwrap()
        }

        // not solvable because there is no presignature event.
        assert!(get_full_order(&mut db).await.unwrap().presignature_pending);

        // solvable because once presignature event is observed.
        pre_signature_event(&mut db, 0, order.owner, order.uid, true).await;
        assert!(!get_full_order(&mut db).await.unwrap().presignature_pending);

        // not solvable because "unsigned" presignature event.
        pre_signature_event(&mut db, 1, order.owner, order.uid, false).await;
        assert!(get_full_order(&mut db).await.unwrap().presignature_pending);

        // solvable once again because of new presignature event.
        pre_signature_event(&mut db, 2, order.owner, order.uid, true).await;
        assert!(!get_full_order(&mut db).await.unwrap().presignature_pending);
    }

    #[tokio::test]
    #[ignore]
    async fn get_orders_with_quote() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        assert!(
            user_orders_with_quote(&mut db, 0, &Default::default())
                .await
                .is_ok()
        )
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_onchain_invalidated_orders() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            uid: ByteArray([2u8; 56]),
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: 3,
            partially_fillable: true,
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();
        let result = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert!(!result.invalidated);
        insert_onchain_invalidation(&mut db, &EventIndex::default(), &order.uid)
            .await
            .unwrap();
        let result = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert!(result.invalidated);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_solvable_orders() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: 3,
            partially_fillable: true,
            creation_timestamp: Utc::now(),
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();

        async fn get_full_order(ex: &mut PgConnection, min_valid_to: i64) -> Option<FullOrder> {
            solvable_orders(ex, min_valid_to, i64::MAX)
                .next()
                .await
                .transpose()
                .unwrap()
        }

        // not solvable because valid to
        assert!(get_full_order(&mut db, 4).await.is_none());

        // not solvable because fully executed
        crate::events::append(
            &mut db,
            &[(
                EventIndex {
                    block_number: 0,
                    log_index: 0,
                },
                Event::Trade(Trade {
                    order_uid: order.uid,
                    sell_amount_including_fee: 10.into(),
                    ..Default::default()
                }),
            )],
        )
        .await
        .unwrap();
        assert!(get_full_order(&mut db, 0).await.is_none());
        crate::events::delete(&mut db, 0).await.unwrap();

        // not solvable because invalidated
        crate::events::append(
            &mut db,
            &[(
                EventIndex {
                    block_number: 0,
                    log_index: 0,
                },
                Event::Invalidation(Invalidation {
                    order_uid: order.uid,
                }),
            )],
        )
        .await
        .unwrap();
        assert!(get_full_order(&mut db, 0).await.is_none());
        crate::events::delete(&mut db, 0).await.unwrap();

        // solvable
        assert!(get_full_order(&mut db, 3).await.is_some());

        // still solvable because only partially filled
        crate::events::append(
            &mut db,
            &[(
                EventIndex {
                    block_number: 0,
                    log_index: 0,
                },
                Event::Trade(Trade {
                    order_uid: order.uid,
                    sell_amount_including_fee: 5.into(),
                    ..Default::default()
                }),
            )],
        )
        .await
        .unwrap();
        assert!(get_full_order(&mut db, 3).await.is_some());

        //no longer solvable, if it is a ethflow-order
        //with shorter user_valid_to from the ethflow
        let ethflow_order = EthOrderPlacement {
            uid: order.uid,
            valid_to: 2,
        };
        insert_or_overwrite_ethflow_order(&mut db, &ethflow_order)
            .await
            .unwrap();

        assert!(get_full_order(&mut db, 3).await.is_none());
        assert!(get_full_order(&mut db, 2).await.is_some());

        // no longer solvable, if there was also a onchain order
        // placement error
        let onchain_order_placement = OnchainOrderPlacement {
            placement_error: Some(OnchainOrderPlacementError::NonZeroFee),
            ..Default::default()
        };
        let event_index = EventIndex {
            block_number: 0,
            log_index: 0,
        };
        insert_onchain_order(&mut db, &event_index, &onchain_order_placement)
            .await
            .unwrap();

        assert!(get_full_order(&mut db, 2).await.is_none());
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_solvable_orders_with_trades() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let sell_token = ByteArray([1u8; 20]);
        let fee_token = ByteArray([2u8; 20]);
        // Sell and buy amount of each trade. Every order sells 10 for 100.
        let orders = [
            (1, OrderKind::Sell, vec![(4, 60), (4, 60)]),
            (2, OrderKind::Sell, vec![(4, 60), (6, 60)]),
            (3, OrderKind::Buy, vec![(4, 40), (4, 40)]),
            (4, OrderKind::Buy, vec![(4, 40), (4, 60)]),
            (5, OrderKind::Sell, vec![]),
        ];
        for (id, kind, trades) in orders {
            let uid = ByteArray([id; 56]);
            let order = Order {
                uid,
                kind,
                sell_token,
                sell_amount: 10.into(),
                buy_amount: 100.into(),
                ..Default::default()
            };
            insert_order(&mut db, &order).await.unwrap();
            for (index, (sell_amount, buy_amount)) in (0..).zip(trades) {
                let event_index = EventIndex {
                    block_number: id.into(),
                    log_index: index,
                };
                let trade = Trade {
                    order_uid: uid,
                    sell_amount_including_fee: sell_amount.into(),
                    buy_amount: buy_amount.into(),
                    fee_amount: 1.into(),
                };
                crate::events::insert_trade(&mut db, &event_index, &trade)
                    .await
                    .unwrap();
                let fee = Asset {
                    amount: 3.into(),
                    token: fee_token,
                };
                crate::order_execution::save(&mut db, &uid, index, id.into(), fee, &[])
                    .await
                    .unwrap();
            }
        }

        let solvable: HashSet<_> = solvable_orders(&mut db, 0, i64::MAX)
            .map_ok(|o| {
                let sums = [o.sum_sell, o.sum_buy, o.sum_fee, o.executed_fee];
                (o.uid, sums, o.executed_fee_token)
            })
            .try_collect()
            .await
            .unwrap();
        // The filled orders 2 and 4 are missing.
        let sums = |sums: [i32; 4]| sums.map(BigDecimal::from);
        assert_eq!(
            solvable,
            hashset![
                (ByteArray([1; 56]), sums([8, 120, 2, 6]), fee_token),
                (ByteArray([3; 56]), sums([8, 80, 2, 6]), fee_token),
                (ByteArray([5; 56]), sums([0, 0, 0, 0]), sell_token),
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_open_orders_by_time_or_uids() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        async fn get_open_orders_by_time_or_uids(
            ex: &mut PgConnection,
            after_timestamp: DateTime<Utc>,
            uids: &[OrderUid],
        ) -> HashSet<OrderUid> {
            open_orders_by_time_or_uids(ex, uids, after_timestamp, i64::MAX)
                .map_ok(|o| o.uid)
                .try_collect()
                .await
                .unwrap()
        }

        let now = Utc::now();
        let order_a = Order {
            uid: ByteArray([1u8; 56]),
            creation_timestamp: now,
            ..Default::default()
        };
        insert_order(&mut db, &order_a).await.unwrap();
        let order_b = Order {
            uid: ByteArray([2u8; 56]),
            creation_timestamp: now + Duration::seconds(10),
            ..Default::default()
        };
        insert_order(&mut db, &order_b).await.unwrap();
        let order_c = Order {
            uid: ByteArray([3u8; 56]),
            cancellation_timestamp: Some(now + Duration::seconds(20)),
            ..Default::default()
        };
        insert_order(&mut db, &order_c).await.unwrap();

        // Check fetching by timestamp only.
        // Early timestamp should cover all the orders.
        assert_eq!(
            get_open_orders_by_time_or_uids(
                &mut db,
                now - Duration::seconds(1),
                Default::default()
            )
            .await,
            hashset![
                ByteArray([1u8; 56]),
                ByteArray([2u8; 56]),
                ByteArray([3u8; 56]),
            ]
        );
        // Only 2 orders created after `now`.
        assert_eq!(
            get_open_orders_by_time_or_uids(&mut db, now, Default::default()).await,
            hashset![ByteArray([2u8; 56]), ByteArray([3u8; 56]),]
        );
        // Only 1 order created after `now + 10s`
        assert_eq!(
            get_open_orders_by_time_or_uids(
                &mut db,
                now + Duration::seconds(10),
                Default::default()
            )
            .await,
            hashset![ByteArray([3u8; 56]),]
        );
        // Even though no orders should be returned after the provided
        // timestamp, specified order UIDs list helps to return all the
        // requested orders.
        assert_eq!(
            get_open_orders_by_time_or_uids(
                &mut db,
                now + Duration::seconds(20),
                &[
                    ByteArray([1u8; 56]),
                    ByteArray([2u8; 56]),
                    ByteArray([3u8; 56]),
                ]
            )
            .await,
            hashset![
                ByteArray([1u8; 56]),
                ByteArray([2u8; 56]),
                ByteArray([3u8; 56]),
            ]
        )
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_roundtrip_wait_for_cow() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: 10_000,
            wait_for_cow: true,
            valid_from: Some(0),
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();

        let order_ = read_order(&mut db, &order.uid).await.unwrap().unwrap();
        assert!(order_.wait_for_cow);
        assert_eq!(order, order_);

        let full_order = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert!(full_order.wait_for_cow);

        let solvable: Vec<_> = solvable_orders(&mut db, 0, 0).try_collect().await.unwrap();
        assert_eq!(solvable.len(), 1);
        assert!(solvable[0].wait_for_cow);

        let open: Vec<_> =
            open_orders_by_time_or_uids(&mut db, &[order.uid], DateTime::<Utc>::MAX_UTC, 0)
                .try_collect()
                .await
                .unwrap();
        assert_eq!(open.len(), 1);
        assert!(open[0].wait_for_cow);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_wait_for_cow_orders_wait_for_their_valid_from() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        async fn solvable_uids(ex: &mut PgConnection, now: i64) -> HashSet<OrderUid> {
            solvable_orders(ex, 0, now)
                .map_ok(|o| o.uid)
                .try_collect()
                .await
                .unwrap()
        }
        async fn incremental_uids(ex: &mut PgConnection, now: i64) -> HashSet<OrderUid> {
            open_orders_by_time_or_uids(ex, &[ByteArray([1u8; 56])], DateTime::<Utc>::MAX_UTC, now)
                .map_ok(|o| o.uid)
                .try_collect()
                .await
                .unwrap()
        }
        // Only the crossing branch: no uids, and a checkpoint after the
        // order's creation.
        async fn crossing_uids(
            ex: &mut PgConnection,
            checkpoint: i64,
            now: i64,
        ) -> HashSet<OrderUid> {
            open_orders_by_time_or_uids(
                ex,
                &[],
                DateTime::from_timestamp(checkpoint, 0).unwrap(),
                now,
            )
            .map_ok(|o| o.uid)
            .try_collect()
            .await
            .unwrap()
        }

        let waiting = Order {
            uid: ByteArray([1u8; 56]),
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: 10_000,
            wait_for_cow: true,
            ..Default::default()
        };
        insert_order(&mut db, &waiting).await.unwrap();

        // Without `valid_from`, the order is never solvable.
        assert!(solvable_uids(&mut db, 5_000).await.is_empty());
        assert!(incremental_uids(&mut db, 5_000).await.is_empty());
        assert!(crossing_uids(&mut db, 900, 5_000).await.is_empty());

        // `valid_from` is written once.
        assert_eq!(
            set_valid_from_of_pending_wait_for_cow_orders(&mut db, 1_000)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            set_valid_from_of_pending_wait_for_cow_orders(&mut db, 2_000)
                .await
                .unwrap(),
            0
        );
        let order = read_order(&mut db, &waiting.uid).await.unwrap().unwrap();
        assert_eq!(order.valid_from, Some(1_000));

        // From `valid_from` on, it is solvable like any other order.
        assert!(solvable_uids(&mut db, 999).await.is_empty());
        assert!(incremental_uids(&mut db, 999).await.is_empty());
        assert_eq!(solvable_uids(&mut db, 1_000).await, hashset![waiting.uid]);
        assert_eq!(
            incremental_uids(&mut db, 1_000).await,
            hashset![waiting.uid]
        );

        // An order placed long before its batch isn't changed when it becomes
        // valid, so the incremental update picks it up through `valid_from`
        // crossing the checkpoint...
        assert!(crossing_uids(&mut db, 900, 999).await.is_empty());
        assert_eq!(
            crossing_uids(&mut db, 900, 1_000).await,
            hashset![waiting.uid]
        );
        // ...and only once: later updates start after `valid_from`.
        assert!(crossing_uids(&mut db, 1_000, 1_500).await.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_solvable_orders_valid_from() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        async fn solvable_uids(ex: &mut PgConnection, now: i64) -> HashSet<OrderUid> {
            // `min_valid_to = now` mirrors production so `valid_to` expiry is
            // enforced.
            solvable_orders(ex, now, now)
                .map_ok(|o| o.uid)
                .try_collect()
                .await
                .unwrap()
        }

        let gated = Order {
            uid: ByteArray([1u8; 56]),
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            // `valid_to` is past every checked `now`.
            valid_to: 10_000,
            partially_fillable: true,
            creation_timestamp: Utc::now(),
            valid_from: Some(1_000),
            ..Default::default()
        };
        insert_order(&mut db, &gated).await.unwrap();

        // Gated out before valid_from.
        assert!(solvable_uids(&mut db, 999).await.is_empty());
        // Eligible exactly at, and after, valid_from.
        assert_eq!(solvable_uids(&mut db, 1_000).await, hashset![gated.uid]);
        assert_eq!(solvable_uids(&mut db, 2_000).await, hashset![gated.uid]);

        let ungated = Order {
            uid: ByteArray([2u8; 56]),
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: 100,
            partially_fillable: true,
            creation_timestamp: Utc::now(),
            valid_from: None,
            ..Default::default()
        };
        insert_order(&mut db, &ungated).await.unwrap();
        assert_eq!(solvable_uids(&mut db, 0).await, hashset![ungated.uid]);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_open_orders_valid_from_transition() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        async fn incremental_uids(
            ex: &mut PgConnection,
            after: DateTime<Utc>,
            now: i64,
        ) -> HashSet<OrderUid> {
            open_orders_by_time_or_uids(ex, &[], after, now)
                .map_ok(|o| o.uid)
                .try_collect()
                .await
                .unwrap()
        }

        // Anchor all times to one base so the margins survive second
        // boundaries.
        let base = Utc::now();
        let checkpoint = base;
        let valid_from = base.timestamp() + 50; // future relative to the checkpoint

        // Created before the checkpoint, so only a `valid_from` crossing can
        // pick them up.
        let created_before = base - Duration::seconds(100);

        let valid = Order {
            uid: ByteArray([1u8; 56]),
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: valid_from + 100,
            partially_fillable: true,
            creation_timestamp: created_before,
            valid_from: Some(valid_from),
            ..Default::default()
        };
        // This order will already be expired by the time it
        // would become eligible, so it must not be picked up.
        let expired = Order {
            uid: ByteArray([2u8; 56]),
            kind: OrderKind::Sell,
            sell_amount: 10.into(),
            buy_amount: 100.into(),
            valid_to: valid_from - 10,
            partially_fillable: true,
            creation_timestamp: created_before,
            valid_from: Some(valid_from),
            ..Default::default()
        };
        insert_order(&mut db, &valid).await.unwrap();
        insert_order(&mut db, &expired).await.unwrap();

        assert!(
            incremental_uids(&mut db, checkpoint, valid_from - 1)
                .await
                .is_empty()
        );
        assert_eq!(
            incremental_uids(&mut db, checkpoint, valid_from).await,
            hashset![valid.uid]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_orders_in_tx() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let uid = |i: u8| ByteArray([i; 56]);
        let tx_hash = |i: u8| ByteArray([i; 32]);
        let uid_to_order = |uid: &OrderUid| Order {
            uid: *uid,
            ..Default::default()
        };
        let trade = |block_number, log_index, order_uid| {
            (
                EventIndex {
                    block_number,
                    log_index,
                },
                Event::Trade(Trade {
                    order_uid,
                    ..Default::default()
                }),
            )
        };
        let settlement = |block_number, log_index, transaction_hash| {
            (
                EventIndex {
                    block_number,
                    log_index,
                },
                Event::Settlement(Settlement {
                    transaction_hash,
                    ..Default::default()
                }),
            )
        };

        for i in 0..8 {
            insert_order(&mut db, &uid_to_order(&uid(i))).await.unwrap();
        }
        let events = &[
            // first block, 1 settlement, 1 order
            trade(0, 0, uid(0)),
            settlement(0, 1, tx_hash(0)),
            // second block, 3 settlements with 2 orders each
            trade(1, 0, uid(1)),
            trade(1, 1, uid(2)),
            settlement(1, 2, tx_hash(1)),
            trade(1, 3, uid(3)),
            trade(1, 4, uid(4)),
            settlement(1, 5, tx_hash(2)),
            trade(1, 6, uid(5)),
            trade(1, 7, uid(6)),
            settlement(1, 8, tx_hash(3)),
            // third block, 1 settlement, 1 order
            trade(2, 0, uid(7)),
            settlement(2, 1, tx_hash(4)),
        ];
        crate::events::append(&mut db, events).await.unwrap();

        for (tx_hash, expected_uids) in [
            (tx_hash(0), &[uid(0)] as &[OrderUid]),
            (tx_hash(1), &[uid(1), uid(2)]),
            (tx_hash(2), &[uid(3), uid(4)]),
            (tx_hash(3), &[uid(5), uid(6)]),
            (tx_hash(4), &[uid(7)]),
        ] {
            let actual = full_orders_in_tx(&mut db, &tx_hash)
                .map_ok(|order| order.uid)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            assert_eq!(actual, expected_uids);
        }
    }

    async fn two_orders(db: &mut PgTransaction<'_>) -> (OrderUid, OrderUid) {
        let (order_a, order_b) = (ByteArray([1; 56]), ByteArray([2; 56]));
        for uid in [order_a, order_b] {
            insert_order(
                db,
                &Order {
                    uid,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        (order_a, order_b)
    }

    async fn fill(db: &mut PgTransaction<'_>, order_uid: OrderUid, log_index: i64) {
        crate::events::append(
            db,
            &[(
                EventIndex {
                    block_number: 0,
                    log_index,
                },
                Event::Trade(Trade {
                    order_uid,
                    ..Default::default()
                }),
            )],
        )
        .await
        .unwrap();
    }

    /// Attributes `gas_used` to the settled trades at a gas price of 10;
    /// `None` leaves the settlement unattributed.
    async fn settle(db: &mut PgTransaction<'_>, log_index: i64, tx: u8, gas_used: Option<u64>) {
        crate::events::append(
            db,
            &[(
                EventIndex {
                    block_number: 0,
                    log_index,
                },
                Event::Settlement(Settlement {
                    transaction_hash: ByteArray([tx; 32]),
                    ..Default::default()
                }),
            )],
        )
        .await
        .unwrap();
        if let Some(gas_used) = gas_used {
            crate::trades::attribute_gas_cost(
                db,
                EventIndex {
                    block_number: 0,
                    log_index,
                },
                BigDecimal::from(gas_used),
                BigDecimal::from(10),
                &[],
            )
            .await
            .unwrap();
        }
    }

    async fn order_gas(db: &mut PgConnection, uid: OrderUid) -> Option<BigDecimal> {
        single_full_order_with_quote(db, &uid)
            .await
            .unwrap()
            .unwrap()
            .full_order
            .gas_cost
    }

    /// An order's gas cost sums its share of each settlement that filled it,
    /// and becomes unknown as soon as any fill is unattributed.
    #[tokio::test]
    #[ignore]
    async fn postgres_order_gas_cost_across_fills() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();
        let (order_a, order_b) = two_orders(&mut db).await;

        // 100 gas at price 10, split over this settlement's two trades.
        fill(&mut db, order_a, 0).await;
        fill(&mut db, order_b, 1).await;
        settle(&mut db, 2, 0, Some(100)).await;
        assert_eq!(order_gas(&mut db, order_a).await, Some(500.into()));
        assert_eq!(order_gas(&mut db, order_b).await, Some(500.into()));

        // order_a fills again, alone, so it adds that settlement's whole 3000.
        fill(&mut db, order_a, 3).await;
        settle(&mut db, 4, 1, Some(300)).await;
        let mut batch = many_full_orders_with_quotes(&mut db, &[order_a, order_b])
            .await
            .unwrap();
        batch.sort_by_key(|order| order.full_order.uid.0);
        assert_eq!(
            batch
                .iter()
                .map(|order| (order.full_order.uid, order.full_order.gas_cost.clone()))
                .collect::<Vec<_>>(),
            vec![(order_a, Some(3500.into())), (order_b, Some(500.into()))]
        );

        // A fill that was never attributed makes order_a's total unknown.
        fill(&mut db, order_a, 5).await;
        settle(&mut db, 6, 2, None).await;
        assert!(order_gas(&mut db, order_a).await.is_none());
        assert_eq!(order_gas(&mut db, order_b).await, Some(500.into()));
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_latest_settlement_block() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        assert_eq!(latest_settlement_block(&mut db).await.unwrap(), 0);
        let event = (
            EventIndex {
                block_number: 0,
                log_index: 0,
            },
            Event::Settlement(Default::default()),
        );
        crate::events::append(&mut db, &[event]).await.unwrap();
        assert_eq!(latest_settlement_block(&mut db).await.unwrap(), 0);
        let event = (
            EventIndex {
                block_number: 3,
                log_index: 0,
            },
            Event::Settlement(Default::default()),
        );
        crate::events::append(&mut db, &[event]).await.unwrap();
        assert_eq!(latest_settlement_block(&mut db).await.unwrap(), 3);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_limit_order_executed() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order_uid = ByteArray([1; 56]);
        insert_order(
            &mut db,
            &Order {
                uid: order_uid,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let fee: BigDecimal = 0.into();
        let order = single_full_order_with_quote(&mut db, &order_uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(order.executed_fee, fee);

        let fee: BigDecimal = 1.into();
        crate::order_execution::save(
            &mut db,
            &order_uid,
            1,
            0,
            Asset {
                amount: fee.clone(),
                token: Default::default(),
            },
            &[],
        )
        .await
        .unwrap();

        let order = single_full_order_with_quote(&mut db, &order_uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(order.executed_fee, fee);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_order_app_data() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let order = Order {
            ..Default::default()
        };
        insert_order(&mut db, &order).await.unwrap();
        let full_order = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert!(full_order.full_app_data.is_none());
        let full_app_data = vec![0u8, 1, 2];
        crate::app_data::insert(&mut db, &order.app_data, &full_app_data)
            .await
            .unwrap();
        let full_order = single_full_order_with_quote(&mut db, &order.uid)
            .await
            .unwrap()
            .unwrap()
            .full_order;
        assert_eq!(full_order.full_app_data, Some(full_app_data));
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_updated_order_uids_after() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        async fn get_updated_order_uids_after(
            ex: &mut PgConnection,
            after_block: i64,
        ) -> HashSet<OrderUid> {
            updated_order_uids_after(ex, after_block)
                .await
                .unwrap()
                .into_iter()
                .collect()
        }

        // trades table
        let (index_a, event_a) = {
            (
                EventIndex {
                    block_number: 1,
                    ..Default::default()
                },
                Trade {
                    order_uid: ByteArray([1u8; 56]),
                    sell_amount_including_fee: BigDecimal::from(10),
                    buy_amount: BigDecimal::from(100),
                    fee_amount: BigDecimal::from(1),
                },
            )
        };
        let (index_b, event_b) = {
            (
                EventIndex {
                    block_number: 2,
                    ..Default::default()
                },
                Trade {
                    order_uid: ByteArray([1u8; 56]),
                    sell_amount_including_fee: BigDecimal::from(20),
                    buy_amount: BigDecimal::from(200),
                    fee_amount: BigDecimal::from(2),
                },
            )
        };
        let (index_c, event_c) = {
            (
                EventIndex {
                    block_number: 1,
                    log_index: 1,
                },
                Trade {
                    order_uid: ByteArray([2u8; 56]),
                    sell_amount_including_fee: BigDecimal::from(40),
                    buy_amount: BigDecimal::from(400),
                    fee_amount: BigDecimal::from(4),
                },
            )
        };

        crate::events::insert_trade(&mut db, &index_a, &event_a)
            .await
            .unwrap();
        crate::events::insert_trade(&mut db, &index_b, &event_b)
            .await
            .unwrap();
        crate::events::insert_trade(&mut db, &index_c, &event_c)
            .await
            .unwrap();

        assert!(get_updated_order_uids_after(&mut db, 2).await.is_empty());
        assert_eq!(
            get_updated_order_uids_after(&mut db, 0).await,
            hashset![ByteArray([1u8; 56]), ByteArray([2u8; 56])]
        );

        // order_execution table
        crate::order_execution::save(
            &mut db,
            &ByteArray([1u8; 56]),
            1,
            1,
            Asset {
                amount: BigDecimal::from(1),
                token: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        crate::order_execution::save(
            &mut db,
            &ByteArray([1u8; 56]),
            2,
            2,
            Asset {
                amount: BigDecimal::from(2),
                token: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        crate::order_execution::save(
            &mut db,
            &ByteArray([1u8; 56]),
            3,
            0,
            Asset {
                amount: BigDecimal::from(4),
                token: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        crate::order_execution::save(
            &mut db,
            &ByteArray([3u8; 56]),
            2,
            3,
            Asset {
                amount: BigDecimal::from(4),
                token: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            get_updated_order_uids_after(&mut db, 0).await,
            hashset![
                ByteArray([1u8; 56]),
                ByteArray([2u8; 56]),
                ByteArray([3u8; 56])
            ]
        );

        // invalidations table
        let invalidation_events = vec![
            (
                EventIndex {
                    block_number: 1,
                    ..Default::default()
                },
                Event::Invalidation(Invalidation {
                    order_uid: ByteArray([1u8; 56]),
                }),
            ),
            (
                EventIndex {
                    block_number: 0,
                    ..Default::default()
                },
                Event::Invalidation(Invalidation {
                    order_uid: ByteArray([2u8; 56]),
                }),
            ),
            (
                EventIndex {
                    block_number: 1,
                    log_index: 1,
                },
                Event::Invalidation(Invalidation {
                    order_uid: ByteArray([4u8; 56]),
                }),
            ),
        ];
        crate::events::append(&mut db, &invalidation_events)
            .await
            .unwrap();

        assert_eq!(
            get_updated_order_uids_after(&mut db, 0).await,
            hashset![
                ByteArray([1u8; 56]),
                ByteArray([2u8; 56]),
                ByteArray([3u8; 56]),
                ByteArray([4u8; 56])
            ]
        );

        // onchain_order_invalidations table
        insert_onchain_invalidation(
            &mut db,
            &EventIndex {
                block_number: 0,
                ..Default::default()
            },
            &ByteArray([3u8; 56]),
        )
        .await
        .unwrap();
        insert_onchain_invalidation(
            &mut db,
            &EventIndex {
                block_number: 1,
                ..Default::default()
            },
            &ByteArray([2u8; 56]),
        )
        .await
        .unwrap();
        insert_onchain_invalidation(
            &mut db,
            &EventIndex {
                block_number: 1,
                ..Default::default()
            },
            &ByteArray([5u8; 56]),
        )
        .await
        .unwrap();

        assert_eq!(
            get_updated_order_uids_after(&mut db, 0).await,
            hashset![
                ByteArray([1u8; 56]),
                ByteArray([2u8; 56]),
                ByteArray([3u8; 56]),
                ByteArray([4u8; 56]),
                ByteArray([5u8; 56])
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_get_quote_with_no_metadata_and_validity() {
        // This test checks backward compatibility
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let quote = Quote {
            order_uid: Default::default(),
            gas_amount: 1.,
            gas_price: 2.,
            sell_token_price: 3.,
            sell_amount: 4.into(),
            buy_amount: 5.into(),
            solver: ByteArray([1; 20]),
            verified: false,
            metadata: Default::default(),

            quote_id: None,
        };

        // insert quote with verified and metadata fields stored as NULL
        insert_quote_and_update_on_conflict(&mut db, &quote)
            .await
            .unwrap();

        let quote_ = read_quote(&mut db, &quote.order_uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(quote, quote_);
    }
}
