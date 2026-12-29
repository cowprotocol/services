//! The order endpoints: orders with their fill state by uid.

pub mod dto;

use {
    crate::infra::{
        api::{State, error, extract},
        db,
    },
    axum::{Json, http::StatusCode},
    std::time::{SystemTime, UNIX_EPOCH},
};

/// Handle `GET /api/v1/orders/{uid}`.
pub async fn order(
    state: axum::extract::State<State>,
    extract::PathUid(uid): extract::PathUid,
) -> Result<Json<dto::Order>, error::Reply> {
    let row = db::find_order_by_uid(state.pool(), uid)
        .await
        .map_err(|err| {
            tracing::error!(?err, "order lookup failed");
            error::reply(StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError", "")
        })?
        .ok_or_else(|| error::reply(StatusCode::NOT_FOUND, "NotFound", "Order was not found"))?;
    let block_height = block_height_for(&state, &row).await;
    Ok(Json(dto::Order::new(row, now_unix(), block_height)))
}

/// The most uids one `by_uids` request may name. The EVM orderbook uses the
/// same limit.
const ORDER_UID_LIMIT: usize = 128;

/// Handle `POST /api/v1/orders/by_uids`: the orders with their fill state,
/// in no particular order. Uids with no order are left out.
pub async fn orders_by_uids(
    state: axum::extract::State<State>,
    extract::Json(uids): extract::Json<Vec<dto::Uid>>,
) -> Result<Json<Vec<dto::OrderByUidResult>>, error::Reply> {
    if uids.len() > ORDER_UID_LIMIT {
        return Err(error::reply(
            StatusCode::BAD_REQUEST,
            "TooManyOrderUids",
            format!("Request exceeds maximum number of order UIDs of {ORDER_UID_LIMIT}"),
        ));
    }
    let uids: Vec<_> = uids.into_iter().map(|dto::Uid(uid)| uid).collect();
    let rows = db::find_orders_by_uids(state.pool(), &uids)
        .await
        .map_err(|err| {
            tracing::error!(?err, "orders by uids lookup failed");
            error::reply(StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError", "")
        })?;
    let now = now_unix();
    // Only a pending creation has a deadline to check against the chain.
    let pending = rows.iter().any(|row| row.last_valid_block_height.is_some());
    let block_height = if pending {
        state.block_height().await
    } else {
        None
    };
    Ok(Json(
        rows.into_iter()
            .map(|row| dto::OrderByUidResult {
                order: dto::Order::new(row, now, block_height),
            })
            .collect(),
    ))
}

/// The chain height to check `row`'s creation deadline against. Only a pending
/// creation has one, so other orders skip the RPC call.
pub(super) async fn block_height_for(state: &State, row: &db::OrderRow) -> Option<i64> {
    if row.last_valid_block_height.is_some() {
        state.block_height().await
    } else {
        None
    }
}

pub(super) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after the unix epoch")
        .as_secs()
        .try_into()
        .expect("unix seconds fit i64")
}
