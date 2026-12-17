//! Database access for the Solana autopilot.

use {
    crate::domain::{
        auction::{Order, OrderKind},
        fee::{FeePolicy, Origin, PolicyWithOrigin, Quote},
    },
    anyhow::{Context, Result},
    bigdecimal::{BigDecimal, ToPrimitive},
    chain_types::solana::{AppData, IntentHash, Pubkey},
    chrono::{DateTime, Utc},
    database::{
        byte_array::ByteArray,
        solana::{OrderEventLabel, PolicyKind, PolicyOrigin},
    },
    sqlx::{PgExecutor, PgPool, Postgres, QueryBuilder},
    std::time::Duration,
};

/// The channel the schema's `solana.settlements` trigger notifies.
pub const SETTLEMENT_FINALIZED_CHANNEL: &str = "solana_settlement_finalized";

/// Fee policies per `INSERT`. A statement binds at most `u16::MAX` values and
/// a policy takes 9.
const FEE_POLICIES_CHUNK: usize = u16::MAX as usize / 9;

/// Tables the `autopilot_table_rows` gauge counts exactly.
const TABLES: &[&str] = &[
    "app_data",
    "auctions",
    "dead_letter",
    "indexer_state",
    "order_execution",
    "order_pda",
    "quotes",
    "reference_scores",
    "settlement_executions",
    "settlements",
    "trades",
];

/// Tables the gauge reports from the planner's estimate: a full scan every
/// minute would weigh on the largest ones.
const LARGE_TABLES: &[&str] = &[
    "competition_auctions",
    "fee_policies",
    "orders",
    "order_events",
    "order_quotes",
    "proposed_solutions",
    "proposed_trade_executions",
];

/// The `solana.orders` columns auction assembly reads, with the quote
/// `solana.order_quotes` links the order to and the document
/// `solana.app_data` stores under its app data hash.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct OrderRow {
    pub uid: ByteArray<32>,
    pub owner: ByteArray<32>,
    pub receiver: Option<ByteArray<32>>,
    pub sell_token: ByteArray<32>,
    pub buy_token: ByteArray<32>,
    pub sell_token_account: ByteArray<32>,
    pub buy_token_account: ByteArray<32>,
    pub sell_amount: BigDecimal,
    pub buy_amount: BigDecimal,
    pub valid_to: i64,
    pub kind: database::solana::OrderKind,
    pub partially_fillable: bool,
    pub order_pda: ByteArray<32>,
    pub app_data: ByteArray<32>,
    pub created_on_chain: bool,
    pub executed: BigDecimal,
    pub creation: Option<Vec<u8>>,
    pub quote_sell_amount: Option<BigDecimal>,
    pub quote_buy_amount: Option<BigDecimal>,
    pub quote_execution_cost: Option<BigDecimal>,
    pub quote_solver: Option<ByteArray<32>>,
    pub full_app_data: Option<Vec<u8>>,
}

/// Orders open for solving: unexpired, settleable by a driver, not cancelled
/// and not fully filled. A pending sponsored order whose stored creation
/// transaction died at `block_height` is excluded, and a `None` height skips
/// that check rather than excluding everything. Settleable means the driver can
/// produce the order PDA: it already exists on chain (an order placed via
/// `CreateOrder` directly), or the driver can create it at settlement time from
/// a signed intent or a presigned transaction.
pub async fn open_orders(
    ex: impl PgExecutor<'_>,
    now_unix: i64,
    block_height: Option<i64>,
) -> Result<Vec<OrderRow>> {
    let _timer = query_timer("open_orders");
    const QUERY: &str = r#"
SELECT o.uid, o.owner, o.receiver, o.sell_token, o.buy_token, o.sell_token_account,
       o.buy_token_account, o.sell_amount, o.buy_amount, o.valid_to,
       o.kind, o.partially_fillable, o.order_pda, o.app_data,
       p.order_uid IS NOT NULL AS created_on_chain,
       CASE o.kind
           WHEN 'sell' THEN COALESCE(p.amount_withdrawn, 0)
           ELSE COALESCE(p.amount_received, 0)
       END AS executed,
       CASE WHEN p.order_uid IS NULL THEN o.presigned_transaction END AS creation,
       q.sell_amount AS quote_sell_amount,
       q.buy_amount AS quote_buy_amount,
       q.execution_cost AS quote_execution_cost,
       q.solver AS quote_solver,
       a.full_app_data
FROM solana.orders o
LEFT JOIN solana.order_pda p ON p.order_uid = o.uid
LEFT JOIN solana.order_quotes q ON q.order_uid = o.uid
LEFT JOIN solana.app_data a ON a.contract_app_data = o.app_data
WHERE o.valid_to >= $1
  AND NOT o.quote_pending
  AND NOT COALESCE(p.is_reorged, false)
  AND (o.valid_from IS NULL OR o.valid_from <= $1)
  AND (o.intent_signature IS NOT NULL
       OR o.presigned_transaction IS NOT NULL
       OR p.order_uid IS NOT NULL)
  AND p.cancellation_timestamp IS NULL
  AND ($2::bigint IS NULL
       OR o.presigned_transaction IS NULL
       OR p.order_uid IS NOT NULL
       OR o.last_valid_block_height >= $2)
  AND COALESCE(
      CASE o.kind
          WHEN 'sell' THEN p.amount_withdrawn < o.sell_amount
          ELSE p.amount_received < o.buy_amount
      END,
      true)
ORDER BY o.uid
    "#;
    sqlx::query_as(QUERY)
        .bind(now_unix)
        .bind(block_height)
        .fetch_all(ex)
        .await
        .context("read open solana.orders")
}

/// Pending sponsored orders whose stored creation transaction died at
/// `block_height` and that carry no `invalid` event yet. Orders past
/// `valid_to` are left out: they expired either way, and the bound keeps the
/// scan small.
pub async fn unrecorded_dead_creations(
    ex: impl PgExecutor<'_>,
    now_unix: i64,
    block_height: i64,
) -> Result<Vec<ByteArray<32>>> {
    let _timer = query_timer("unrecorded_dead_creations");
    const QUERY: &str = r#"
SELECT o.uid
FROM solana.orders o
LEFT JOIN solana.order_pda p ON p.order_uid = o.uid
WHERE o.valid_to >= $1
  AND o.presigned_transaction IS NOT NULL
  AND p.order_uid IS NULL
  AND o.last_valid_block_height < $2
  AND NOT EXISTS (
      SELECT 1 FROM solana.order_events e
      WHERE e.order_uid = o.uid AND e.label = $3
  )
ORDER BY o.uid
    "#;
    sqlx::query_scalar(QUERY)
        .bind(now_unix)
        .bind(block_height)
        .bind(OrderEventLabel::Invalid)
        .fetch_all(ex)
        .await
        .context("read unrecorded dead solana.orders creations")
}

/// Latest slot the indexer fully processed. `None` before the indexer's first
/// write. `solana.indexer_state` is a single-row table.
pub async fn last_indexed_slot(ex: impl PgExecutor<'_>) -> Result<Option<i64>> {
    let _timer = query_timer("last_indexed_slot");
    const QUERY: &str = r#"SELECT slot FROM solana.indexer_state"#;
    sqlx::query_scalar(QUERY)
        .fetch_optional(ex)
        .await
        .context("read solana.indexer_state slot")
}

/// A window closed as landed, for the caller's log line.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct LandedWindow {
    pub solver: ByteArray<32>,
    pub end_slot: i64,
    pub submitted_signature: ByteArray<64>,
}

/// A sponsored order's stored creation, for an order the indexer has not
/// seen on chain yet.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct StoredCreation {
    pub uid: ByteArray<32>,
    pub owner: ByteArray<32>,
    /// The order account the creation opens.
    pub order_pda: ByteArray<32>,
    /// The owner-signed creation transaction in the wire format.
    pub transaction: Vec<u8>,
}

/// The stored creations of the given orders the indexer has not seen on
/// chain yet, oldest first.
pub async fn pending_creations(
    ex: impl PgExecutor<'_>,
    uids: &[Vec<u8>],
) -> Result<Vec<StoredCreation>> {
    let _timer = query_timer("pending_creations");
    const QUERY: &str = r#"
SELECT o.uid, o.owner, o.order_pda, o.presigned_transaction AS transaction
FROM solana.orders o
LEFT JOIN solana.order_pda p ON p.order_uid = o.uid
WHERE o.uid = ANY($1)
  AND o.presigned_transaction IS NOT NULL
  AND p.order_uid IS NULL
ORDER BY o.creation_timestamp, o.uid
    "#;
    sqlx::query_as(QUERY)
        .bind(uids)
        .fetch_all(ex)
        .await
        .context("read pending solana.orders creations")
}

/// Lower a pending sponsored creation's stored deadline to `height`, a height
/// its blockhash is known dead at. Never raises it.
pub async fn expire_creation(ex: impl PgExecutor<'_>, uid: &[u8], height: i64) -> Result<()> {
    let _timer = query_timer("expire_creation");
    const QUERY: &str = r#"
UPDATE solana.orders
SET last_valid_block_height = LEAST(last_valid_block_height, $2)
WHERE uid = $1 AND last_valid_block_height IS NOT NULL
    "#;
    sqlx::query(QUERY)
        .bind(uid)
        .bind(height)
        .execute(ex)
        .await
        .context("expire the solana.orders creation")?;
    Ok(())
}

/// Clears `quote_pending` on every order created at least `grace_period` ago,
/// so the next cut takes it without a quote. Returns how many it cleared. A
/// row locked by another transaction is skipped, since the orderbook may be
/// linking its quote.
pub async fn time_out_quote_holds(ex: impl PgExecutor<'_>, grace_period: Duration) -> Result<u64> {
    let _timer = query_timer("time_out_quote_holds");
    const QUERY: &str = r#"
UPDATE solana.orders SET quote_pending = false
WHERE uid IN (
    SELECT uid FROM solana.orders
    WHERE quote_pending AND creation_timestamp <= now() - make_interval(secs => $1)
    FOR UPDATE SKIP LOCKED)
    "#;
    let result = sqlx::query(QUERY)
        .bind(grace_period.as_secs_f64())
        .execute(ex)
        .await
        .context("clear solana.orders.quote_pending after the grace period")?;
    Ok(result.rows_affected())
}

/// Open a settlement-execution window for a dispatched settlement.
pub async fn open_settlement_window(
    ex: impl PgExecutor<'_>,
    auction_id: i64,
    solver: Pubkey,
    solution_uid: i64,
    start_slot: i64,
    deadline_slot: i64,
) -> Result<()> {
    let _timer = query_timer("open_settlement_window");
    const QUERY: &str = r#"
INSERT INTO solana.settlement_executions
    (auction_id, solver, solution_uid, start_timestamp, start_slot, deadline_slot)
VALUES ($1, $2, $3, now(), $4, $5)
ON CONFLICT (auction_id, solver, solution_uid) DO NOTHING
    "#;
    sqlx::query(QUERY)
        .bind(auction_id)
        .bind(solver.0)
        .bind(solution_uid)
        .bind(start_slot)
        .bind(deadline_slot)
        .execute(ex)
        .await
        .context("open settlement execution window")?;
    Ok(())
}

/// Close a window whose settlement provably never reached the chain. The
/// window spans no slots, so it ends where it started. Only an open window
/// closes: an observed settlement outranks a driver's report.
pub async fn reject_settlement_window(
    ex: impl PgExecutor<'_>,
    auction_id: i64,
    solver: Pubkey,
    solution_uid: i64,
) -> Result<()> {
    let _timer = query_timer("reject_settlement_window");
    const QUERY: &str = r#"
UPDATE solana.settlement_executions
SET outcome = 'rejected', end_timestamp = now(), end_slot = start_slot
WHERE auction_id = $1 AND solver = $2 AND solution_uid = $3 AND outcome IS NULL
    "#;
    sqlx::query(QUERY)
        .bind(auction_id)
        .bind(solver.0)
        .bind(solution_uid)
        .execute(ex)
        .await
        .context("reject settlement execution window")?;
    Ok(())
}

/// Close a window whose settlement landed and failed on chain, as the driver
/// reported: the transaction cannot land again. A timed-out window closes
/// too, since the deadline sweep can run before the driver answers. The end
/// slot is the tip at the report.
pub async fn revert_settlement_window(
    ex: impl PgExecutor<'_>,
    auction_id: i64,
    solver: Pubkey,
    solution_uid: i64,
    slot: i64,
) -> Result<()> {
    let _timer = query_timer("revert_settlement_window");
    const QUERY: &str = r#"
UPDATE solana.settlement_executions
SET outcome = 'reverted', end_timestamp = now(), end_slot = $4
WHERE auction_id = $1 AND solver = $2 AND solution_uid = $3
  AND (outcome IS NULL OR outcome = 'timeout')
    "#;
    sqlx::query(QUERY)
        .bind(auction_id)
        .bind(solver.0)
        .bind(solution_uid)
        .bind(slot)
        .execute(ex)
        .await
        .context("revert settlement execution window")?;
    Ok(())
}

/// Record a winner skipped before dispatch as a window already closed as
/// skipped. No transaction went out, so its orders are not in flight.
pub async fn skip_settlement_window(
    ex: impl PgExecutor<'_>,
    auction_id: i64,
    solver: Pubkey,
    solution_uid: i64,
    slot: i64,
    deadline_slot: i64,
) -> Result<()> {
    let _timer = query_timer("skip_settlement_window");
    const QUERY: &str = r#"
INSERT INTO solana.settlement_executions
    (auction_id, solver, solution_uid, start_timestamp, end_timestamp, start_slot, end_slot,
     deadline_slot, outcome)
VALUES ($1, $2, $3, now(), now(), $4, $4, $5, 'skipped')
ON CONFLICT (auction_id, solver, solution_uid) DO NOTHING
    "#;
    sqlx::query(QUERY)
        .bind(auction_id)
        .bind(solver.0)
        .bind(solution_uid)
        .bind(slot)
        .bind(deadline_slot)
        .execute(ex)
        .await
        .context("record skipped settlement execution window")?;
    Ok(())
}

/// Close the auction's windows against the settlements the indexer recorded.
/// A settlement carries no solution uid, so a window is matched through its
/// solution's trade executions: the solver's settlement that traded one of
/// them is the one that executed it. The matched settlement row takes the
/// window's solution uid. A window already closed as timed out upgrades to
/// landed: the settlement executed, just late, and lateness stays visible as
/// `end_slot` past `deadline_slot`.
pub async fn close_landed_windows(
    ex: impl PgExecutor<'_>,
    auction_id: i64,
) -> Result<Vec<LandedWindow>> {
    let _timer = query_timer("close_landed_windows");
    const QUERY: &str = r#"
WITH landed AS (
    UPDATE solana.settlement_executions e
    SET outcome = 'landed', end_timestamp = now(), end_slot = s.slot,
        submitted_signature = s.tx_signature
    FROM solana.settlements s
    WHERE e.auction_id = $1
      AND s.auction_id = e.auction_id
      AND s.solver = e.solver
      AND (e.outcome IS NULL OR e.outcome = 'timeout')
      AND EXISTS (
          SELECT 1
          FROM solana.proposed_trade_executions pte
          JOIN solana.trades t
            ON t.tx_signature = s.tx_signature
           AND t.instruction_index = s.instruction_index
           AND t.order_uid = pte.order_uid
          WHERE pte.auction_id = e.auction_id AND pte.solution_uid = e.solution_uid
      )
    RETURNING e.solver, e.solution_uid, e.end_slot, e.submitted_signature,
              s.instruction_index
),
attributed AS (
    UPDATE solana.settlements s
    SET solution_uid = landed.solution_uid
    FROM landed
    WHERE s.tx_signature = landed.submitted_signature
      AND s.instruction_index = landed.instruction_index
)
SELECT solver, end_slot, submitted_signature FROM landed
    "#;
    sqlx::query_as(QUERY)
        .bind(auction_id)
        .fetch_all(ex)
        .await
        .context("close landed settlement execution windows")
}

/// Close one open window whose deadline is at or before the slot as timed
/// out. Answers whether it did.
pub async fn expire_settlement_window(
    ex: impl PgExecutor<'_>,
    auction_id: i64,
    solver: Pubkey,
    solution_uid: i64,
    slot: i64,
) -> Result<bool> {
    let _timer = query_timer("expire_settlement_window");
    const QUERY: &str = r#"
UPDATE solana.settlement_executions
SET outcome = 'timeout', end_timestamp = now(), end_slot = $4
WHERE auction_id = $1 AND solver = $2 AND solution_uid = $3
  AND outcome IS NULL AND deadline_slot <= $4
    "#;
    let result = sqlx::query(QUERY)
        .bind(auction_id)
        .bind(solver.0)
        .bind(solution_uid)
        .bind(slot)
        .execute(ex)
        .await
        .context("expire the settlement execution window")?;
    Ok(result.rows_affected() > 0)
}

/// Close every open window whose deadline is at or before the slot as timed
/// out, returning their auction ids.
pub async fn expire_settlement_windows(ex: impl PgExecutor<'_>, slot: i64) -> Result<Vec<i64>> {
    let _timer = query_timer("expire_settlement_windows");
    const QUERY: &str = r#"
UPDATE solana.settlement_executions
SET outcome = 'timeout', end_timestamp = now(), end_slot = $1
WHERE outcome IS NULL AND deadline_slot <= $1
RETURNING auction_id
    "#;
    sqlx::query_scalar(QUERY)
        .bind(slot)
        .fetch_all(ex)
        .await
        .context("expire settlement execution windows")
}

/// Auction ids of open windows, the seed re-read set.
pub async fn open_window_auction_ids(ex: impl PgExecutor<'_>) -> Result<Vec<i64>> {
    let _timer = query_timer("open_window_auction_ids");
    sqlx::query_scalar("SELECT auction_id FROM solana.settlement_executions WHERE outcome IS NULL")
        .fetch_all(ex)
        .await
        .context("read open settlement execution windows")
}

/// Orders inside a winning solution whose settlement may still land by its
/// deadline: the indexer has not processed the deadline slot, no settlement
/// of the auction traded the order, and no `rejected`, `skipped` or
/// `reverted` window says the solution never went out or already failed on
/// chain.
/// `processed_slot` is the slot the indexer has processed up to. Landing is
/// checked per order through the settlement's trades:
/// `settlements.solution_uid` is written only when the window closes, and
/// one solver may win several solutions of one auction.
pub async fn in_flight_orders(
    ex: impl PgExecutor<'_>,
    processed_slot: i64,
) -> Result<Vec<ByteArray<32>>> {
    let _timer = query_timer("in_flight_orders");
    const QUERY: &str = r#"
SELECT DISTINCT pte.order_uid
FROM solana.competition_auctions ca
JOIN solana.proposed_solutions ps ON ps.auction_id = ca.id AND ps.is_winner
JOIN solana.proposed_trade_executions pte
  ON pte.auction_id = ca.id AND pte.solution_uid = ps.uid
WHERE ca.deadline_slot > $1
  AND NOT EXISTS (
      SELECT 1
      FROM solana.settlements s
      JOIN solana.trades t
        ON t.tx_signature = s.tx_signature AND t.instruction_index = s.instruction_index
      WHERE s.auction_id = ca.id AND t.order_uid = pte.order_uid
  )
  AND NOT EXISTS (
      SELECT 1 FROM solana.settlement_executions se
      WHERE se.auction_id = ca.id AND se.solution_uid = ps.uid
        AND se.outcome IN ('rejected', 'skipped', 'reverted')
  )
    "#;
    sqlx::query_scalar(QUERY)
        .bind(processed_slot)
        .fetch_all(ex)
        .await
        .context("read in-flight orders")
}

/// The solvable orders for a fresh auction cut.
pub async fn cut(
    ex: impl PgExecutor<'_>,
    now_unix: i64,
    block_height: Option<i64>,
) -> Result<Vec<Order>> {
    Ok(orders_from_rows(
        open_orders(ex, now_unix, block_height).await?,
    ))
}

/// Replace the current auction and answer the id its identity column
/// allocated, the source of sequential auction ids.
pub async fn replace_current_auction(
    pool: &sqlx::PgPool,
    tip_slot: i64,
    json: &serde_json::Value,
) -> Result<i64> {
    let _timer = query_timer("replace_current_auction");
    let mut tx = pool.begin().await.context("begin auction replacement")?;
    sqlx::query("DELETE FROM solana.auctions")
        .execute(&mut *tx)
        .await
        .context("delete the previous auction")?;
    let id = sqlx::query_scalar(
        "INSERT INTO solana.auctions (tip_slot, json) VALUES ($1, $2) RETURNING id",
    )
    .bind(tip_slot)
    .bind(sqlx::types::Json(json))
    .fetch_one(&mut *tx)
    .await
    .context("insert the current auction")?;
    tx.commit().await.context("commit auction replacement")?;
    Ok(id)
}

/// One execution inside a proposed solution.
pub struct ProposedTrade {
    pub order_uid: ByteArray<32>,
    pub executed_sell: BigDecimal,
    pub executed_buy: BigDecimal,
    /// What the driver took from the fill, in the order's surplus token.
    pub fee: Option<BigDecimal>,
}

/// One proposed solution of a competition, with its executions.
pub struct ProposedSolution {
    /// Autopilot-generated, unique within the auction.
    pub uid: i64,
    /// Solver-assigned, unique only within one driver response.
    pub id: i64,
    pub solver: ByteArray<32>,
    pub is_winner: bool,
    pub filtered_out: bool,
    pub score: BigDecimal,
    pub trades: Vec<ProposedTrade>,
}

/// A winning solver's reference score: the winners' total score with that
/// solver's solutions removed.
pub struct ReferenceScore {
    pub solver: ByteArray<32>,
    pub score: BigDecimal,
}

/// A competition outcome as persisted after ranking.
pub struct Competition {
    pub auction_id: i64,
    pub tip_slot: i64,
    pub deadline_slot: i64,
    pub order_uids: Vec<Vec<u8>>,
    pub price_tokens: Vec<Vec<u8>>,
    pub price_values: Vec<BigDecimal>,
    /// The penalty cap of each order in lamports, aligned with `order_uids`.
    /// `None` when penalty caps are not configured.
    pub penalty_caps_native: Option<Vec<BigDecimal>>,
    pub solutions: Vec<ProposedSolution>,
    pub reference_scores: Vec<ReferenceScore>,
    /// The policies of every order a ranked solution trades, in application
    /// order.
    pub fee_policies: Vec<(ByteArray<32>, Vec<PolicyWithOrigin>)>,
}

/// Persist a competition: the auction snapshot, every proposed solution with
/// its executions, and the traded orders' fee policies, in one transaction.
pub async fn persist_competition(pool: &sqlx::PgPool, competition: &Competition) -> Result<()> {
    let _timer = query_timer("persist_competition");
    let mut tx = pool.begin().await.context("begin competition persist")?;
    sqlx::query(
        "INSERT INTO solana.competition_auctions (id, tip_slot, deadline_slot, order_uids, \
         price_tokens, price_values, penalty_caps_native) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(competition.auction_id)
    .bind(competition.tip_slot)
    .bind(competition.deadline_slot)
    .bind(&competition.order_uids)
    .bind(&competition.price_tokens)
    .bind(&competition.price_values)
    .bind(&competition.penalty_caps_native)
    .execute(&mut *tx)
    .await
    .context("insert competition auction")?;
    if !competition.solutions.is_empty() {
        let mut insert = QueryBuilder::<Postgres>::new(
            "INSERT INTO solana.proposed_solutions (auction_id, uid, id, solver, is_winner, \
             filtered_out, score) ",
        );
        insert.push_values(&competition.solutions, |mut row, solution| {
            row.push_bind(competition.auction_id)
                .push_bind(solution.uid)
                .push_bind(solution.id)
                .push_bind(solution.solver)
                .push_bind(solution.is_winner)
                .push_bind(solution.filtered_out)
                .push_bind(&solution.score);
        });
        insert
            .build()
            .execute(&mut *tx)
            .await
            .context("insert proposed solutions")?;
    }
    let trades: Vec<_> = competition
        .solutions
        .iter()
        .flat_map(|solution| {
            solution
                .trades
                .iter()
                .map(move |trade| (solution.uid, trade))
        })
        .collect();
    if !trades.is_empty() {
        let mut insert = QueryBuilder::<Postgres>::new(
            "INSERT INTO solana.proposed_trade_executions (auction_id, solution_uid, order_uid, \
             executed_sell, executed_buy, fee) ",
        );
        insert.push_values(trades, |mut row, (solution_uid, trade)| {
            row.push_bind(competition.auction_id)
                .push_bind(solution_uid)
                .push_bind(trade.order_uid)
                .push_bind(&trade.executed_sell)
                .push_bind(&trade.executed_buy)
                .push_bind(&trade.fee);
        });
        insert
            .build()
            .execute(&mut *tx)
            .await
            .context("insert proposed trade executions")?;
    }
    if !competition.reference_scores.is_empty() {
        let mut insert = QueryBuilder::<Postgres>::new(
            "INSERT INTO solana.reference_scores (auction_id, solver, reference_score) ",
        );
        insert.push_values(&competition.reference_scores, |mut row, reference| {
            row.push_bind(competition.auction_id)
                .push_bind(reference.solver)
                .push_bind(&reference.score);
        });
        insert
            .build()
            .execute(&mut *tx)
            .await
            .context("insert reference scores")?;
    }
    let policies: Vec<_> = competition
        .fee_policies
        .iter()
        .flat_map(|(order_uid, policies)| policies.iter().map(move |policy| (order_uid, policy)))
        .collect();
    for policies in policies.chunks(FEE_POLICIES_CHUNK) {
        let mut insert = QueryBuilder::<Postgres>::new(
            "INSERT INTO solana.fee_policies (auction_id, order_uid, kind, surplus_factor, \
             surplus_max_volume_factor, price_improvement_factor, \
             price_improvement_max_volume_factor, volume_factor, origin) ",
        );
        insert.push_values(policies, |mut row, &(order_uid, policy)| {
            let (kind, surplus, price_improvement, volume) = match policy.policy {
                FeePolicy::Surplus {
                    factor,
                    max_volume_factor,
                } => (
                    PolicyKind::Surplus,
                    Some((factor, max_volume_factor)),
                    None,
                    None,
                ),
                FeePolicy::PriceImprovement {
                    factor,
                    max_volume_factor,
                    ..
                } => (
                    PolicyKind::PriceImprovement,
                    None,
                    Some((factor, max_volume_factor)),
                    None,
                ),
                FeePolicy::Volume { factor } => (PolicyKind::Volume, None, None, Some(factor)),
            };
            row.push_bind(competition.auction_id)
                .push_bind(*order_uid)
                .push_bind(kind)
                .push_bind(surplus.map(|(factor, _)| factor))
                .push_bind(surplus.map(|(_, cap)| cap))
                .push_bind(price_improvement.map(|(factor, _)| factor))
                .push_bind(price_improvement.map(|(_, cap)| cap))
                .push_bind(volume)
                .push_bind(match policy.origin {
                    Origin::Protocol => PolicyOrigin::Protocol,
                    Origin::Partner => PolicyOrigin::Partner,
                });
        });
        insert
            .build()
            .execute(&mut *tx)
            .await
            .context("insert fee policies")?;
    }
    tx.commit().await.context("commit competition persist")
}

/// A row the indexer wrote always converts (on-chain values fit the domain
/// types), so a failure means corrupt data. The corrupt order is skipped
/// instead of failing the cut, which would block solving for every other
/// order.
fn orders_from_rows(rows: Vec<OrderRow>) -> Vec<Order> {
    rows.into_iter()
        .filter_map(|row| {
            let uid = row.uid;
            Order::try_from(row)
                .map_err(|err| {
                    tracing::warn!(uid = %const_hex::encode_prefixed(uid.0), ?err, "skipping corrupt order row")
                })
                .ok()
        })
        .collect()
}

impl TryFrom<OrderRow> for Order {
    type Error = anyhow::Error;

    fn try_from(row: OrderRow) -> Result<Self> {
        Ok(Order {
            uid: IntentHash(row.uid.0),
            owner: Pubkey(row.owner.0),
            receiver: row.receiver.map(|receiver| Pubkey(receiver.0)),
            sell_token: Pubkey(row.sell_token.0),
            buy_token: Pubkey(row.buy_token.0),
            sell_token_account: Pubkey(row.sell_token_account.0),
            buy_token_account: Pubkey(row.buy_token_account.0),
            sell_amount: to_amount(&row.sell_amount).context("sell_amount")?,
            buy_amount: to_amount(&row.buy_amount).context("buy_amount")?,
            valid_to: row.valid_to.try_into().context("valid_to")?,
            kind: match row.kind {
                database::solana::OrderKind::Sell => OrderKind::Sell,
                database::solana::OrderKind::Buy => OrderKind::Buy,
            },
            partially_fillable: row.partially_fillable,
            order_pda: Pubkey(row.order_pda.0),
            app_data: AppData(row.app_data.0),
            created_on_chain: row.created_on_chain,
            executed: to_amount(&row.executed).context("executed")?,
            creation: row.creation,
            sell_balance: None,
            quote: linked_quote(
                row.kind,
                row.quote_sell_amount.as_ref(),
                row.quote_buy_amount.as_ref(),
                row.quote_execution_cost.as_ref(),
                row.quote_solver,
            ),
            protocol_fees: Vec::new(),
            protocol_app_data: row
                .full_app_data
                .as_deref()
                .and_then(|document| app_data::solana::parse(document).ok())
                .unwrap_or_default(),
            penalty_cap: None,
        })
    }
}

/// The quote `solana.order_quotes` links an order to, net of its execution
/// cost, which comes out of the side the order does not fix: a sell order's
/// quote buys less, a buy order's sells more. `None` for an unlinked order.
/// A quote amount past `u64` or a cost the amount cannot absorb also leaves
/// the order unlinked instead of dropping it, out of market as the orderbook
/// classed it.
pub(super) fn linked_quote(
    kind: database::solana::OrderKind,
    sell_amount: Option<&BigDecimal>,
    buy_amount: Option<&BigDecimal>,
    execution_cost: Option<&BigDecimal>,
    solver: Option<ByteArray<32>>,
) -> Option<Quote> {
    let (sell_amount, buy_amount, execution_cost) = (
        sell_amount?.to_u64()?,
        buy_amount?.to_u64()?,
        execution_cost?.to_u64()?,
    );
    let (sell_amount, buy_amount) = match kind {
        database::solana::OrderKind::Sell => (sell_amount, buy_amount.checked_sub(execution_cost)?),
        database::solana::OrderKind::Buy => (sell_amount.checked_add(execution_cost)?, buy_amount),
    };
    Some(Quote {
        sell_amount,
        buy_amount,
        fee: 0,
        solver: Pubkey(solver?.0),
    })
}

/// Token amounts are `numeric(20,0)` in the database, u64 on chain.
pub(super) fn to_amount(value: &BigDecimal) -> Result<u64> {
    value
        .to_u64()
        .with_context(|| format!("amount {value} does not fit u64"))
}

/// Deletes the quotes that expired by `now`. Returns how many.
pub async fn remove_expired_quotes(ex: impl PgExecutor<'_>, now: DateTime<Utc>) -> Result<u64> {
    let _timer = query_timer("remove_expired_quotes");
    const QUERY: &str = r#"DELETE FROM solana.quotes WHERE expiration_timestamp < $1"#;
    let result = sqlx::query(QUERY)
        .bind(now)
        .execute(ex)
        .await
        .context("delete expired quotes")?;
    Ok(result.rows_affected())
}

/// Deletes the order events recorded before `timestamp`, except `invalid`
/// ones: [`unrecorded_dead_creations`] reads them to record each dead
/// creation once. Returns how many.
pub async fn delete_order_events_before(
    ex: impl PgExecutor<'_>,
    timestamp: DateTime<Utc>,
) -> Result<u64> {
    let _timer = query_timer("delete_order_events_before");
    const QUERY: &str = r#"DELETE FROM solana.order_events WHERE timestamp < $1 AND label <> $2"#;
    let result = sqlx::query(QUERY)
        .bind(timestamp)
        .bind(OrderEventLabel::Invalid)
        .execute(ex)
        .await
        .context("delete old order events")?;
    Ok(result.rows_affected())
}

/// Starts timing a query, recorded under `query` when the timer drops.
pub(super) fn query_timer(query: &str) -> prometheus::HistogramTimer {
    Metrics::instance(observe::metrics::get_storage_registry())
        .unwrap()
        .database_queries
        .with_label_values(&[query])
        .start_timer()
}

/// Refreshes `autopilot_table_rows` every minute. The first refresh waits a
/// minute so the counts stay off the busy startup.
pub fn spawn_table_rows_metric(pool: PgPool) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Err(err) = update_table_rows(&pool).await {
                tracing::error!(?err, "failed to update table rows metric");
            }
        }
    });
}

async fn update_table_rows(pool: &PgPool) -> Result<()> {
    let metrics = Metrics::instance(observe::metrics::get_storage_registry()).unwrap();
    for &table in TABLES {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM solana.{table}"))
            .fetch_one(pool)
            .await?;
        metrics.table_rows.with_label_values(&[table]).set(count);
    }
    for &table in LARGE_TABLES {
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT GREATEST(reltuples, 0)::bigint FROM pg_class WHERE oid = \
             'solana.{table}'::regclass"
        ))
        .fetch_one(pool)
        .await?;
        metrics.table_rows.with_label_values(&[table]).set(count);
    }
    Ok(())
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Rows per `solana.*` table, exact for small tables and the planner's
    /// estimate for large ones.
    #[metric(name = "autopilot_table_rows", labels("table"))]
    table_rows: prometheus::IntGaugeVec,

    /// Query durations, by query.
    #[metric(
        name = "autopilot_database_queries",
        labels("type"),
        buckets(
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 40.0, 50.0,
            60.0, 70.0, 80.0, 90.0
        )
    )]
    database_queries: prometheus::HistogramVec,
}

#[cfg(test)]
mod tests {
    use {
        super::{
            Competition,
            FEE_POLICIES_CHUNK,
            FeePolicy,
            Origin,
            PolicyWithOrigin,
            Quote,
            delete_order_events_before,
            in_flight_orders,
            last_indexed_slot,
            open_orders,
            persist_competition,
            remove_expired_quotes,
            revert_settlement_window,
            skip_settlement_window,
            time_out_quote_holds,
            unrecorded_dead_creations,
        },
        app_data::solana::ProtocolAppData,
        bigdecimal::{BigDecimal, ToPrimitive},
        chain_types::solana::Pubkey,
        chrono::Utc,
        database::byte_array::ByteArray,
        sqlx::PgTransaction,
        std::time::Duration,
    };

    fn conversion_row() -> super::OrderRow {
        super::OrderRow {
            uid: ByteArray([1; 32]),
            owner: ByteArray([2; 32]),
            receiver: None,
            sell_token: ByteArray([3; 32]),
            buy_token: ByteArray([4; 32]),
            sell_token_account: ByteArray([5; 32]),
            buy_token_account: ByteArray([6; 32]),
            sell_amount: BigDecimal::from(u64::MAX),
            buy_amount: BigDecimal::from(1_000u64),
            valid_to: 42,
            kind: database::solana::OrderKind::Sell,
            partially_fillable: false,
            order_pda: ByteArray([7; 32]),
            app_data: ByteArray([0; 32]),
            created_on_chain: true,
            executed: BigDecimal::from(0u64),
            creation: None,
            quote_sell_amount: None,
            quote_buy_amount: None,
            quote_execution_cost: None,
            quote_solver: None,
            full_app_data: None,
        }
    }

    fn linked_row(kind: database::solana::OrderKind, execution_cost: u64) -> super::OrderRow {
        super::OrderRow {
            kind,
            quote_sell_amount: Some(BigDecimal::from(1_000u64)),
            quote_buy_amount: Some(BigDecimal::from(2_000u64)),
            quote_execution_cost: Some(BigDecimal::from(execution_cost)),
            quote_solver: Some(ByteArray([9; 32])),
            ..conversion_row()
        }
    }

    fn quote(sell_amount: u64, buy_amount: u64) -> Quote {
        Quote {
            sell_amount,
            buy_amount,
            fee: 0,
            solver: Pubkey([9; 32]),
        }
    }

    #[test]
    fn a_stored_document_converts_to_its_parsed_app_data() {
        let recipient = solana_sdk::pubkey::Pubkey::new_unique();
        let asking = super::OrderRow {
            full_app_data: Some(
                format!(
                    r#"{{"metadata":{{"partnerFee":{{"bps":50,"recipient":"{recipient}"}}}}}}"#
                )
                .into_bytes(),
            ),
            ..conversion_row()
        };
        assert_eq!(
            super::Order::try_from(asking).unwrap().protocol_app_data,
            ProtocolAppData {
                partner_fee: vec![app_data::PartnerFee {
                    policy: app_data::FeePolicy::Volume { bps: 50 },
                    recipient,
                }],
            }
        );
        assert_eq!(
            super::Order::try_from(conversion_row())
                .unwrap()
                .protocol_app_data,
            ProtocolAppData::default()
        );
    }

    /// As on EVM. One malformed fee drops the document's other fees too.
    #[test]
    fn a_stored_document_that_does_not_parse_converts_to_an_empty_app_data() {
        let recipient = solana_sdk::pubkey::Pubkey::new_unique();
        for document in [
            "not json".to_owned(),
            // The recipient form of the EVM schema.
            r#"{"metadata":{"partnerFee":{"bps":50,"recipient":"0x0202020202020202020202020202020202020202"}}}"#
                .to_owned(),
            format!(
                r#"{{"metadata":{{"partnerFee":[{{"bps":50,"recipient":"{recipient}"}},{{"bps":50}}]}}}}"#
            ),
            // Arrays where the schema has objects.
            format!(r#"{{"metadata":[{{"bps":50,"recipient":"{recipient}"}}]}}"#),
            format!(r#"[{{"partnerFee":{{"bps":50,"recipient":"{recipient}"}}}}]"#),
        ] {
            let row = super::OrderRow {
                full_app_data: Some(document.clone().into_bytes()),
                ..conversion_row()
            };
            assert_eq!(
                super::Order::try_from(row).unwrap().protocol_app_data,
                ProtocolAppData::default(),
                "{document}"
            );
        }
    }

    #[test]
    fn a_linked_quote_converts_with_a_zero_fee() {
        assert_eq!(
            super::Order::try_from(conversion_row()).unwrap().quote,
            None
        );
        let linked = linked_row(database::solana::OrderKind::Sell, 0);
        assert_eq!(
            super::Order::try_from(linked).unwrap().quote,
            Some(quote(1_000, 2_000))
        );
        // The orderbook stores the quote's unfixed side unchecked, so it can
        // exceed `u64`. The order then stays in the auction without a quote.
        let oversized = super::OrderRow {
            quote_buy_amount: Some(BigDecimal::from(u64::MAX) + BigDecimal::from(1u64)),
            ..linked_row(database::solana::OrderKind::Sell, 0)
        };
        assert_eq!(super::Order::try_from(oversized).unwrap().quote, None);
    }

    /// The quote's execution cost comes out of the side the order does not
    /// fix: a sell order's quote buys less, a buy order's sells more. A cost
    /// the amount cannot absorb leaves the order without a quote.
    #[test]
    fn a_linked_quote_converts_net_of_its_execution_cost() {
        let converted = |kind, execution_cost| {
            super::Order::try_from(linked_row(kind, execution_cost))
                .unwrap()
                .quote
        };
        assert_eq!(
            converted(database::solana::OrderKind::Sell, 100),
            Some(quote(1_000, 1_900))
        );
        assert_eq!(
            converted(database::solana::OrderKind::Buy, 100),
            Some(quote(1_100, 2_000))
        );
        assert_eq!(converted(database::solana::OrderKind::Sell, 2_001), None);
        assert_eq!(converted(database::solana::OrderKind::Buy, u64::MAX), None);
    }

    #[test]
    fn converts_a_row_and_rejects_out_of_range_values() {
        let order = super::Order::try_from(conversion_row()).unwrap();
        assert_eq!(order.sell_amount, u64::MAX);
        assert_eq!(order.kind, crate::domain::auction::OrderKind::Sell);

        let mut too_big = conversion_row();
        too_big.sell_amount = BigDecimal::from(u64::MAX) + BigDecimal::from(1u64);
        assert!(super::Order::try_from(too_big).is_err());
    }

    #[test]
    fn a_corrupt_row_is_skipped_not_fatal() {
        let mut corrupt = conversion_row();
        corrupt.sell_amount = BigDecimal::from(u64::MAX) + BigDecimal::from(1u64);
        let orders = super::orders_from_rows(vec![conversion_row(), corrupt]);
        assert_eq!(orders.len(), 1);
    }

    async fn insert_order(
        tx: &mut PgTransaction<'_>,
        n: u8,
        valid_to: i64,
        signed: bool,
        kind: database::solana::OrderKind,
    ) {
        sqlx::query(
            r#"
INSERT INTO solana.orders (uid, owner, sell_token, buy_token, sell_token_account,
    buy_token_account, sell_amount, buy_amount, valid_to, kind,
    partially_fillable, app_data, intent_signature, creation_timestamp, order_pda)
VALUES ($1, $2, $2, $2, $2, $2, 1000, 2000, $3, $6, false, $2, $4, now(), $5)
            "#,
        )
        .bind(ByteArray([n; 32]))
        .bind(ByteArray([0xAA; 32]))
        .bind(valid_to)
        .bind(signed.then_some(ByteArray([0xBB; 64])))
        .bind(ByteArray([n | 0x80; 32]))
        .bind(kind)
        .execute(&mut **tx)
        .await
        .unwrap();
    }

    async fn insert_pda(
        tx: &mut PgTransaction<'_>,
        n: u8,
        cancelled: bool,
        withdrawn: i64,
        received: i64,
    ) {
        sqlx::query(
            r#"
INSERT INTO solana.order_pda (order_uid, created_by, cancellation_timestamp,
    amount_withdrawn, amount_received)
VALUES ($1, $2, CASE WHEN $3 THEN now() END, $4, $5)
            "#,
        )
        .bind(ByteArray([n; 32]))
        .bind(ByteArray([0xCC; 32]))
        .bind(cancelled)
        .bind(withdrawn)
        .bind(received)
        .execute(&mut **tx)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_table_rows_count_every_listed_table() {
        let pool = crate::test_db::pool().await;
        sqlx::query("DELETE FROM solana.app_data")
            .execute(&pool)
            .await
            .unwrap();

        super::update_table_rows(&pool).await.unwrap();
        let metrics = super::Metrics::instance(observe::metrics::get_storage_registry()).unwrap();
        assert_eq!(metrics.table_rows.with_label_values(&["app_data"]).get(), 0);

        sqlx::query(
            "INSERT INTO solana.app_data (contract_app_data, full_app_data) VALUES ($1, $2)",
        )
        .bind([7u8; 32].to_vec())
        .bind(b"{}".to_vec())
        .execute(&pool)
        .await
        .unwrap();
        super::update_table_rows(&pool).await.unwrap();
        assert_eq!(metrics.table_rows.with_label_values(&["app_data"]).get(), 1);
    }

    /// Every policy of a traded order lands in its application order with
    /// the EVM columns and its origin, an order without policies stores no
    /// row.
    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_persist_competition_stores_the_fee_policies_in_order() {
        let pool = crate::test_db::pool().await;
        for table in [
            "fee_policies",
            "reference_scores",
            "proposed_trade_executions",
            "proposed_solutions",
            "competition_auctions",
        ] {
            sqlx::query(&format!("DELETE FROM solana.{table}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        let charged = ByteArray([1; 32]);
        let competition = Competition {
            auction_id: 88,
            tip_slot: 1,
            deadline_slot: 100,
            order_uids: vec![charged.0.to_vec(), vec![2; 32]],
            price_tokens: vec![],
            price_values: vec![],
            penalty_caps_native: None,
            solutions: vec![],
            reference_scores: vec![],
            fee_policies: vec![
                (
                    charged,
                    [
                        (
                            FeePolicy::Surplus {
                                factor: 0.5,
                                max_volume_factor: 0.9,
                            },
                            Origin::Protocol,
                        ),
                        (
                            FeePolicy::PriceImprovement {
                                factor: 0.3,
                                max_volume_factor: 0.01,
                                quote: Quote {
                                    sell_amount: 1,
                                    buy_amount: 2,
                                    fee: 0,
                                    solver: Pubkey([9; 32]),
                                },
                            },
                            Origin::Protocol,
                        ),
                        (FeePolicy::Volume { factor: 0.001 }, Origin::Partner),
                    ]
                    .map(|(policy, origin)| PolicyWithOrigin { policy, origin })
                    .to_vec(),
                ),
                (ByteArray([2; 32]), vec![]),
            ],
        };
        persist_competition(&pool, &competition).await.unwrap();
        let caps: Option<Vec<BigDecimal>> = sqlx::query_scalar(
            "SELECT penalty_caps_native FROM solana.competition_auctions WHERE id = 88",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(caps, None);

        type Row = (
            Vec<u8>,
            String,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<String>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT order_uid, kind::text, surplus_factor, surplus_max_volume_factor, \
             price_improvement_factor, price_improvement_max_volume_factor, volume_factor, \
             origin::text FROM solana.fee_policies WHERE auction_id = 88 ORDER BY \
             application_order",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let uid = charged.0.to_vec();
        assert_eq!(
            rows,
            vec![
                (
                    uid.clone(),
                    "surplus".to_string(),
                    Some(0.5),
                    Some(0.9),
                    None,
                    None,
                    None,
                    Some("protocol".to_string())
                ),
                (
                    uid.clone(),
                    "priceimprovement".to_string(),
                    None,
                    None,
                    Some(0.3),
                    Some(0.01),
                    None,
                    Some("protocol".to_string())
                ),
                (
                    uid,
                    "volume".to_string(),
                    None,
                    None,
                    None,
                    None,
                    Some(0.001),
                    Some("partner".to_string())
                ),
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_persist_competition_stores_more_policies_than_a_statement_binds() {
        let pool = crate::test_db::pool().await;
        crate::test_db::wipe(&pool).await;
        let policy = PolicyWithOrigin {
            policy: FeePolicy::Volume { factor: 0.001 },
            origin: Origin::Protocol,
        };
        let per_order = FEE_POLICIES_CHUNK / 2 + 1;
        let competition = Competition {
            auction_id: 89,
            tip_slot: 1,
            deadline_slot: 100,
            order_uids: vec![],
            price_tokens: vec![],
            price_values: vec![],
            penalty_caps_native: None,
            solutions: vec![],
            reference_scores: vec![],
            fee_policies: vec![
                (ByteArray([1; 32]), vec![policy; per_order]),
                (ByteArray([2; 32]), vec![policy; per_order]),
            ],
        };
        persist_competition(&pool, &competition).await.unwrap();

        let stored: Vec<i32> = sqlx::query_scalar(
            "SELECT get_byte(order_uid, 0) FROM solana.fee_policies WHERE auction_id = 89 ORDER \
             BY application_order",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(stored, [vec![1; per_order], vec![2; per_order]].concat());
    }

    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_a_fee_policy_inserted_without_an_origin_is_the_protocols() {
        let pool = crate::test_db::pool().await;
        crate::test_db::wipe(&pool).await;
        sqlx::query(
            "INSERT INTO solana.fee_policies (auction_id, order_uid, kind, volume_factor) VALUES \
             (90, $1, 'volume', 0.001)",
        )
        .bind([3u8; 32])
        .execute(&pool)
        .await
        .unwrap();

        let origin: Option<String> = sqlx::query_scalar(
            "SELECT origin::text FROM solana.fee_policies WHERE auction_id = 90",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(origin.as_deref(), Some("protocol"));
    }

    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_open_orders_applies_the_solvability_predicates() {
        let pool = crate::test_db::pool().await;
        let mut tx = pool.begin().await.unwrap();

        for table in ["trades", "order_pda", "order_quotes", "orders"] {
            sqlx::query(&format!("DELETE FROM solana.{table}"))
                .execute(&mut *tx)
                .await
                .unwrap();
        }

        // Kept: signed and unexpired, no PDA yet. Placed against a quote.
        insert_order(&mut tx, 1, 2_000, true, database::solana::OrderKind::Sell).await;
        sqlx::query(
            "INSERT INTO solana.order_quotes (order_uid, quote_id, sell_amount, buy_amount, \
             execution_cost, solver) VALUES ($1, 7, 1000, 2100, 150, $2)",
        )
        .bind(ByteArray([1u8; 32]))
        .bind(ByteArray([0xCC; 32]))
        .execute(&mut *tx)
        .await
        .unwrap();
        // Its app data names a stored document, the other orders' does not.
        sqlx::query("UPDATE solana.orders SET app_data = $1 WHERE uid = $2")
            .bind(ByteArray([0xAB; 32]))
            .bind(ByteArray([1u8; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO solana.app_data (contract_app_data, full_app_data) VALUES ($1, '{}')",
        )
        .bind(ByteArray([0xAB; 32]))
        .execute(&mut *tx)
        .await
        .unwrap();
        // Dropped: expired.
        insert_order(&mut tx, 2, 500, true, database::solana::OrderKind::Sell).await;
        // Dropped: no PDA and nothing for the driver to create it from.
        insert_order(&mut tx, 3, 2_000, false, database::solana::OrderKind::Sell).await;
        // Dropped: cancelled on chain.
        insert_order(&mut tx, 4, 2_000, true, database::solana::OrderKind::Sell).await;
        insert_pda(&mut tx, 4, true, 0, 0).await;
        // Dropped: not yet valid.
        insert_order(&mut tx, 9, 2_000, true, database::solana::OrderKind::Sell).await;
        sqlx::query(r#"UPDATE solana.orders SET valid_from = 1_500 WHERE uid = $1"#)
            .bind(database::byte_array::ByteArray([9u8; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();
        // Kept: live PDA, partially filled, paid out to a receiver.
        insert_order(&mut tx, 5, 2_000, true, database::solana::OrderKind::Sell).await;
        insert_pda(&mut tx, 5, false, 999, 0).await;
        sqlx::query(r#"UPDATE solana.orders SET receiver = $1 WHERE uid = $2"#)
            .bind(database::byte_array::ByteArray([0x23u8; 32]))
            .bind(database::byte_array::ByteArray([5u8; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();
        // Kept: created directly on chain, no off-chain material.
        insert_order(&mut tx, 6, 2_000, false, database::solana::OrderKind::Sell).await;
        insert_pda(&mut tx, 6, false, 0, 0).await;
        // Dropped: sell side fully withdrawn.
        insert_order(&mut tx, 7, 2_000, true, database::solana::OrderKind::Sell).await;
        insert_pda(&mut tx, 7, false, 1_000, 0).await;
        // Dropped: buy side fully received.
        insert_order(&mut tx, 8, 2_000, true, database::solana::OrderKind::Buy).await;
        insert_pda(&mut tx, 8, false, 0, 2_000).await;
        // Kept: buy side partially received; the sell counter must not leak
        // into `executed`.
        insert_order(&mut tx, 11, 2_000, true, database::solana::OrderKind::Buy).await;
        insert_pda(&mut tx, 11, false, 300, 500).await;
        // A pending sponsored order whose creation dies at height 150: kept
        // while the chain is below that height or the height is unknown,
        // dropped after.
        insert_order(&mut tx, 10, 2_000, true, database::solana::OrderKind::Sell).await;
        sqlx::query(
            r#"
UPDATE solana.orders
SET presigned_transaction = '\x01', last_valid_block_height = 150
WHERE uid = $1
            "#,
        )
        .bind(database::byte_array::ByteArray([10u8; 32]))
        .execute(&mut *tx)
        .await
        .unwrap();

        let uids = |orders: Vec<super::OrderRow>| -> Vec<u8> {
            orders.iter().map(|order| order.uid.0[0]).collect()
        };
        let orders = open_orders(&mut *tx, 1_000, Some(100)).await.unwrap();
        let executed: Vec<u64> = orders
            .iter()
            .map(|order| order.executed.to_u64().unwrap())
            .collect();
        assert_eq!(executed, vec![0, 999, 0, 0, 500]);
        let receivers: Vec<_> = orders
            .iter()
            .map(|order| order.receiver.map(|receiver| receiver.0))
            .collect();
        assert_eq!(receivers, vec![None, Some([0x23; 32]), None, None, None]);
        let creations: Vec<_> = orders.iter().map(|order| order.creation.clone()).collect();
        assert_eq!(creations, vec![None, None, None, Some(vec![1]), None]);
        // Only the first order carries its linked quote.
        let quotes: Vec<_> = orders
            .iter()
            .map(|order| {
                order
                    .quote_buy_amount
                    .as_ref()
                    .map(|amount| amount.to_u64().unwrap())
            })
            .collect();
        assert_eq!(quotes, vec![Some(2_100), None, None, None, None]);
        assert_eq!(
            orders[0].quote_sell_amount.as_ref().unwrap().to_u64(),
            Some(1_000)
        );
        assert_eq!(
            orders[0].quote_execution_cost.as_ref().unwrap().to_u64(),
            Some(150)
        );
        assert_eq!(orders[0].quote_solver, Some(ByteArray([0xCC; 32])));
        let documents: Vec<_> = orders
            .iter()
            .map(|order| order.full_app_data.as_deref())
            .collect();
        assert_eq!(documents, vec![Some(&b"{}"[..]), None, None, None, None]);
        assert_eq!(uids(orders), vec![1, 5, 6, 10, 11]);
        let orders = open_orders(&mut *tx, 1_000, None).await.unwrap();
        assert_eq!(uids(orders), vec![1, 5, 6, 10, 11]);
        // Boundary: still alive when the chain height equals the stored height.
        let orders = open_orders(&mut *tx, 1_000, Some(150)).await.unwrap();
        assert_eq!(uids(orders), vec![1, 5, 6, 10, 11]);
        let orders = open_orders(&mut *tx, 1_000, Some(151)).await.unwrap();
        assert_eq!(uids(orders), vec![1, 5, 6, 11]);
    }

    /// An order waiting for its quote decision stays out of the cut until the
    /// wait is timed out.
    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_open_orders_skip_orders_awaiting_a_quote() {
        let pool = crate::test_db::pool().await;
        let mut tx = pool.begin().await.unwrap();

        for table in ["trades", "order_pda", "order_quotes", "orders"] {
            sqlx::query(&format!("DELETE FROM solana.{table}"))
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        insert_order(&mut tx, 1, 2_000, true, database::solana::OrderKind::Sell).await;
        insert_order(&mut tx, 2, 2_000, true, database::solana::OrderKind::Sell).await;
        sqlx::query("UPDATE solana.orders SET quote_pending = true WHERE uid = $1")
            .bind(ByteArray([2u8; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();

        let uids = |orders: Vec<super::OrderRow>| -> Vec<u8> {
            orders.iter().map(|order| order.uid.0[0]).collect()
        };
        let orders = open_orders(&mut *tx, 1_000, None).await.unwrap();
        assert_eq!(uids(orders), vec![1]);

        // The order waited less than the grace period.
        let timed_out = time_out_quote_holds(&mut *tx, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(timed_out, 0);
        let orders = open_orders(&mut *tx, 1_000, None).await.unwrap();
        assert_eq!(uids(orders), vec![1]);

        // A zero grace period releases an order stamped in the same instant.
        let timed_out = time_out_quote_holds(&mut *tx, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(timed_out, 1);
        let orders = open_orders(&mut *tx, 1_000, None).await.unwrap();
        assert_eq!(uids(orders), vec![1, 2]);
    }

    /// The timeout leaves a waiting order whose row another transaction
    /// holds, the writer about to link its quote.
    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_quote_hold_timeout_skips_a_locked_row() {
        let pool = crate::test_db::pool().await;
        crate::test_db::wipe(&pool).await;
        let mut tx = pool.begin().await.unwrap();
        insert_order(&mut tx, 1, 2_000, true, database::solana::OrderKind::Sell).await;
        sqlx::query("UPDATE solana.orders SET quote_pending = true")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut linking = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM solana.orders WHERE uid = $1 FOR UPDATE")
            .bind(ByteArray([1u8; 32]))
            .execute(&mut *linking)
            .await
            .unwrap();
        let timed_out = time_out_quote_holds(&pool, Duration::ZERO).await.unwrap();
        assert_eq!(timed_out, 0);

        linking.rollback().await.unwrap();
        let timed_out = time_out_quote_holds(&pool, Duration::ZERO).await.unwrap();
        assert_eq!(timed_out, 1);
    }

    /// A pending sponsored order counts once the chain passes its stored
    /// creation height, until it carries an `invalid` event. Other events do
    /// not stop it. Orders created on chain or past `valid_to` never count.
    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_unrecorded_dead_creations_skip_recorded_ones() {
        let pool = crate::test_db::pool().await;
        let mut tx = pool.begin().await.unwrap();

        for table in ["order_events", "trades", "order_pda", "orders"] {
            sqlx::query(&format!("DELETE FROM solana.{table}"))
                .execute(&mut *tx)
                .await
                .unwrap();
        }

        // Creations dying at height 150: pending (1), created on chain (2),
        // pending but past `valid_to` (3).
        for (n, valid_to) in [(1, 2_000), (2, 2_000), (3, 500)] {
            insert_order(
                &mut tx,
                n,
                valid_to,
                true,
                database::solana::OrderKind::Sell,
            )
            .await;
            sqlx::query(
                r#"
UPDATE solana.orders
SET presigned_transaction = '\x01', last_valid_block_height = 150
WHERE uid = $1
                "#,
            )
            .bind(ByteArray([n; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        insert_pda(&mut tx, 2, false, 0, 0).await;

        async fn dead(tx: &mut PgTransaction<'_>, height: i64) -> Vec<u8> {
            unrecorded_dead_creations(&mut **tx, 1_000, height)
                .await
                .unwrap()
                .iter()
                .map(|uid| uid.0[0])
                .collect()
        }
        async fn record(tx: &mut PgTransaction<'_>, label: database::solana::OrderEventLabel) {
            sqlx::query(
                r#"
INSERT INTO solana.order_events (order_uid, timestamp, label)
VALUES ($1, now(), $2)
                "#,
            )
            .bind(ByteArray([1u8; 32]))
            .bind(label)
            .execute(&mut **tx)
            .await
            .unwrap();
        }

        assert!(dead(&mut tx, 150).await.is_empty());
        assert_eq!(dead(&mut tx, 151).await, vec![1]);
        record(&mut tx, database::solana::OrderEventLabel::Ready).await;
        assert_eq!(dead(&mut tx, 151).await, vec![1]);
        record(&mut tx, database::solana::OrderEventLabel::Invalid).await;
        assert!(dead(&mut tx, 151).await.is_empty());
    }

    /// Held: an order of a winning solution until the indexer has processed
    /// its deadline slot, a timed-out window included. Released: after that,
    /// once a settlement of the auction trades the order, or once the driver
    /// rejects its solution before sending or reports it reverted, a report
    /// after the deadline sweep included. A solver's second winning solution
    /// keeps its hold when the first one lands. Orders of non-winning
    /// solutions are never held.
    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_in_flight_orders_follow_the_winning_settlement() {
        let pool = crate::test_db::pool().await;
        let mut tx = pool.begin().await.unwrap();
        for table in [
            "trades",
            "settlements",
            "settlement_executions",
            "proposed_trade_executions",
            "proposed_solutions",
            "competition_auctions",
        ] {
            sqlx::query(&format!("DELETE FROM solana.{table}"))
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        let winner = ByteArray([0xEE; 32]);
        sqlx::query(
            "INSERT INTO solana.competition_auctions (id, tip_slot, deadline_slot, order_uids, \
             price_tokens, price_values) VALUES (77, 1, 100, '{}', '{}', '{}')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        for (uid, solver, is_winner, order) in [
            (0i64, winner, true, 1u8),
            (1, ByteArray([0xEF; 32]), false, 2),
            (2, winner, true, 3),
        ] {
            sqlx::query(
                "INSERT INTO solana.proposed_solutions (auction_id, uid, id, solver, is_winner, \
                 filtered_out, score) VALUES (77, $1, 7, $2, $3, false, 1)",
            )
            .bind(uid)
            .bind(solver)
            .bind(is_winner)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO solana.proposed_trade_executions (auction_id, solution_uid, \
                 order_uid, executed_sell, executed_buy) VALUES (77, $1, $2, 10, 20)",
            )
            .bind(uid)
            .bind(ByteArray([order; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        async fn held(tx: &mut PgTransaction<'_>, processed: i64) -> Vec<u8> {
            let mut held: Vec<u8> = in_flight_orders(&mut **tx, processed)
                .await
                .unwrap()
                .iter()
                .map(|uid| uid.0[0])
                .collect();
            held.sort_unstable();
            held
        }

        assert_eq!(held(&mut tx, 99).await, vec![1, 3]);
        assert_eq!(held(&mut tx, 100).await, Vec::<u8>::new());

        sqlx::query(
            "INSERT INTO solana.settlement_executions (auction_id, solver, solution_uid, \
             start_timestamp, start_slot, deadline_slot) VALUES (77, $1, 0, now(), 1, 100)",
        )
        .bind(winner)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(held(&mut tx, 50).await, vec![1, 3]);
        sqlx::query(
            "UPDATE solana.settlement_executions SET outcome = 'rejected', end_slot = 2, \
             end_timestamp = now() WHERE auction_id = 77",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(held(&mut tx, 50).await, vec![3]);
        sqlx::query("UPDATE solana.settlement_executions SET outcome = NULL WHERE auction_id = 77")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(held(&mut tx, 50).await, vec![1, 3]);
        sqlx::query(
            "UPDATE solana.settlement_executions SET outcome = 'timeout', end_slot = 100, \
             end_timestamp = now() WHERE auction_id = 77",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(held(&mut tx, 99).await, vec![1, 3]);
        revert_settlement_window(&mut *tx, 77, Pubkey(winner.0), 0, 101)
            .await
            .unwrap();
        assert_eq!(held(&mut tx, 99).await, vec![3]);
        sqlx::query(
            "UPDATE solana.settlement_executions SET outcome = 'timeout' WHERE auction_id = 77",
        )
        .execute(&mut *tx)
        .await
        .unwrap();

        // The solver's settlement trades order 1 only: order 3, its other
        // winning solution, stays held until its own trade lands.
        sqlx::query(
            "INSERT INTO solana.settlements (slot, tx_signature, instruction_index, solver, \
             auction_id) VALUES (10, $1, 0, $2, 77)",
        )
        .bind([9u8; 64])
        .bind(winner)
        .execute(&mut *tx)
        .await
        .unwrap();
        for order in [1u8, 3] {
            sqlx::query(
                "INSERT INTO solana.trades (tx_signature, instruction_index, order_uid, \
                 sell_amount, buy_amount, fee_amount, slot) VALUES ($1, 0, $2, 10, 20, 0, 10)",
            )
            .bind([9u8; 64])
            .bind(ByteArray([order; 32]))
            .execute(&mut *tx)
            .await
            .unwrap();
            assert_eq!(
                held(&mut tx, 50).await,
                if order == 1 { vec![3] } else { vec![] }
            );
        }
    }

    /// A winner skipped before dispatch holds none of its orders.
    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_a_skipped_winner_holds_nothing() {
        let pool = crate::test_db::pool().await;
        crate::test_db::wipe(&pool).await;
        let solver = ByteArray([0xEE; 32]);
        sqlx::query(
            "INSERT INTO solana.competition_auctions (id, tip_slot, deadline_slot, order_uids, \
             price_tokens, price_values) VALUES (77, 1, 100, '{}', '{}', '{}')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO solana.proposed_solutions (auction_id, uid, id, solver, is_winner, \
             filtered_out, score) VALUES (77, 0, 7, $1, true, false, 1)",
        )
        .bind(solver)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO solana.proposed_trade_executions (auction_id, solution_uid, order_uid, \
             executed_sell, executed_buy) VALUES (77, 0, $1, 10, 20)",
        )
        .bind(ByteArray([1u8; 32]))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(in_flight_orders(&pool, 50).await.unwrap().len(), 1);

        skip_settlement_window(&pool, 77, Pubkey(solver.0), 0, 1, 100)
            .await
            .unwrap();
        assert!(in_flight_orders(&pool, 50).await.unwrap().is_empty());
        let outcome: Option<String> = sqlx::query_scalar(
            "SELECT outcome FROM solana.settlement_executions WHERE auction_id = 77",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(outcome.as_deref(), Some("skipped"));
    }

    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_last_indexed_slot_roundtrip() {
        let pool = crate::test_db::pool().await;
        let mut tx = pool.begin().await.unwrap();

        sqlx::query(r#"DELETE FROM solana.indexer_state"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(last_indexed_slot(&mut *tx).await.unwrap(), None);

        sqlx::query(r#"INSERT INTO solana.indexer_state (slot, finalized_slot) VALUES (42, 0)"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(last_indexed_slot(&mut *tx).await.unwrap(), Some(42));
    }

    #[tokio::test]
    #[ignore = "needs the solana.* schema applied to the local database"]
    async fn solana_db_cleanup_deletes_only_expired_rows() {
        let pool = crate::test_db::pool().await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(r#"DELETE FROM solana.quotes"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(r#"DELETE FROM solana.order_events"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            r#"
INSERT INTO solana.quotes (sell_token, buy_token, sell_amount, buy_amount, kind, solver, expiration_timestamp)
VALUES ($1, $1, 1, 2, 'sell', $1, now() - interval '1 minute'),
       ($1, $1, 1, 2, 'sell', $1, now() + interval '1 hour')
            "#,
        )
        .bind(ByteArray([1u8; 32]))
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            r#"
INSERT INTO solana.order_events (order_uid, timestamp, label)
VALUES ($1, now() - interval '40 days', 'created'),
       ($1, now() - interval '40 days', 'invalid'),
       ($1, now(), 'created')
            "#,
        )
        .bind(ByteArray([1u8; 32]))
        .execute(&mut *tx)
        .await
        .unwrap();

        let now = Utc::now();
        assert_eq!(remove_expired_quotes(&mut *tx, now).await.unwrap(), 1);
        assert_eq!(
            delete_order_events_before(&mut *tx, now - chrono::Duration::days(30))
                .await
                .unwrap(),
            1
        );
        let left: (i64, i64) = sqlx::query_as(
            r#"SELECT (SELECT count(*) FROM solana.quotes), (SELECT count(*) FROM solana.order_events)"#,
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(left, (1, 2));
    }
}
