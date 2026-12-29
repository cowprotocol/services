//! Wire shapes of the order endpoints.

use {
    crate::infra::db::OrderRow,
    bigdecimal::BigDecimal,
    chrono::{DateTime, Utc},
    database::solana::OrderKind,
    serde::{Deserialize, Deserializer, Serialize, de},
    serde_with::{DisplayFromStr, serde_as},
    solana_sdk::{pubkey::Pubkey, signature::Signature},
};

/// One order with its fill state, camelCase on the wire, pubkeys as base58,
/// amounts as decimal strings, the uid as `0x`-hex.
#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub uid: String,
    #[serde_as(as = "DisplayFromStr")]
    pub owner: Pubkey,
    /// The wallet `buy_token_account` belongs to, as named at placement: the
    /// wallet it is the associated token account of, or the wallet itself
    /// for a native SOL buy. Null unless placement named a wallet other than
    /// the owner.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub receiver: Option<Pubkey>,
    #[serde_as(as = "DisplayFromStr")]
    pub sell_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    pub buy_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    pub sell_token_account: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    pub buy_token_account: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    pub sell_amount: BigDecimal,
    #[serde_as(as = "DisplayFromStr")]
    pub buy_amount: BigDecimal,
    /// Unix seconds.
    pub valid_to: u32,
    pub kind: Kind,
    pub partially_fillable: bool,
    pub app_data: String,
    /// The document `app_data` is the hash of, null until registered.
    pub full_app_data: Option<String>,
    #[serde_as(as = "DisplayFromStr")]
    pub order_pda: Pubkey,
    pub creation_date: DateTime<Utc>,
    /// The transaction that created the order's account. Absent while a
    /// sponsored creation is pending.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creation_tx_signature: Option<Signature>,
    /// When the indexer recorded the cancellation. Only cancelled orders
    /// carry it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancellation_date: Option<DateTime<Utc>>,
    /// The transaction that cancelled the order. Only cancelled orders
    /// carry it.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancellation_tx_signature: Option<Signature>,
    /// Sell tokens pulled from the order so far.
    #[serde_as(as = "DisplayFromStr")]
    pub executed_sell_amount: BigDecimal,
    /// Equal to `executed_sell_amount`: Solana orders sign no fee.
    #[serde_as(as = "DisplayFromStr")]
    pub executed_sell_amount_before_fees: BigDecimal,
    /// Buy tokens pushed to the order so far.
    #[serde_as(as = "DisplayFromStr")]
    pub executed_buy_amount: BigDecimal,
    /// The fee the order paid across its settlements, execution costs,
    /// solver fees and protocol fees, in `executed_fee_token`.
    #[serde_as(as = "DisplayFromStr")]
    pub executed_fee: BigDecimal,
    /// The token `executed_fee` is in: the sell token.
    #[serde_as(as = "DisplayFromStr")]
    pub executed_fee_token: Pubkey,
    pub status: Status,
    /// The block height a pending sponsored creation dies at. Present only
    /// while the order awaits its on-chain creation: past this height the
    /// stored transaction can no longer land and a fresh signature is needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_valid_block_height: Option<u64>,
}

/// An order uid in a request body: the order's 32-byte intent hash as hex,
/// `0x` prefix optional, like the uid in the order path.
pub struct Uid(pub [u8; 32]);

impl<'de> Deserialize<'de> for Uid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let uid = String::deserialize(deserializer)?;
        const_hex::decode_to_array(&uid)
            .map(Self)
            .map_err(de::Error::custom)
    }
}

/// One element of the `by_uids` response: `{"order": ...}`. The EVM
/// orderbook can also answer `{"error": ...}` for an order that fails to
/// convert, but a Solana row always converts.
#[derive(Debug, Serialize)]
pub struct OrderByUidResult {
    pub order: Order,
}

/// Which amount the order fixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Sell,
    Buy,
}

fn kind(row: &OrderRow) -> Kind {
    match row.kind {
        OrderKind::Sell => Kind::Sell,
        OrderKind::Buy => Kind::Buy,
    }
}

/// Lifecycle of an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Open,
    Fulfilled,
    Cancelled,
    Expired,
}

impl Order {
    /// Assemble the wire order from its row at the given time and chain
    /// block height. A `None` height skips the creation deadline check.
    pub fn new(row: OrderRow, now_unix: i64, block_height: Option<i64>) -> Self {
        let status = status(&row, now_unix, block_height);
        let kind = kind(&row);
        // Cancelling a fully filled order only recovers its account's rent,
        // so only a `cancelled` order reports its cancellation.
        let cancelled = status == Status::Cancelled;
        Self {
            uid: const_hex::encode_prefixed(row.uid.0),
            owner: Pubkey::new_from_array(row.owner.0),
            receiver: row
                .receiver
                .map(|receiver| Pubkey::new_from_array(receiver.0)),
            sell_token: Pubkey::new_from_array(row.sell_token.0),
            buy_token: Pubkey::new_from_array(row.buy_token.0),
            sell_token_account: Pubkey::new_from_array(row.sell_token_account.0),
            buy_token_account: Pubkey::new_from_array(row.buy_token_account.0),
            sell_amount: row.sell_amount,
            buy_amount: row.buy_amount,
            valid_to: row.valid_to.try_into().expect("valid_to fits u32"),
            kind,
            partially_fillable: row.partially_fillable,
            app_data: const_hex::encode_prefixed(row.app_data.0),
            full_app_data: row.full_app_data,
            order_pda: Pubkey::new_from_array(row.order_pda.0),
            creation_date: row.creation_timestamp,
            creation_tx_signature: row
                .created_by_tx
                .map(|signature| Signature::from(signature.0)),
            cancellation_date: row.cancellation_timestamp.filter(|_| cancelled),
            cancellation_tx_signature: row
                .cancelled_by_tx
                .filter(|_| cancelled)
                .map(|signature| Signature::from(signature.0)),
            executed_sell_amount_before_fees: row.amount_withdrawn.clone(),
            executed_sell_amount: row.amount_withdrawn,
            executed_buy_amount: row.amount_received,
            executed_fee: row.executed_fee,
            executed_fee_token: Pubkey::new_from_array(row.sell_token.0),
            status,
            last_valid_block_height: row
                .last_valid_block_height
                .map(|height| height.try_into().expect("block height fits u64")),
        }
    }
}

/// A full fill on the order's own side wins, then cancellation, then expiry.
/// Fulfilled must beat cancelled: reclaiming a filled order's PDA to recover
/// rent stamps a cancellation timestamp, and that cleanup does not undo the
/// fill. Expiry is the intent's `valid_to` passing, or a pending creation
/// whose transaction died: past its block height it can no longer land.
pub fn status(row: &OrderRow, now_unix: i64, block_height: Option<i64>) -> Status {
    let filled = match kind(row) {
        Kind::Sell => row.amount_withdrawn >= row.sell_amount,
        Kind::Buy => row.amount_received >= row.buy_amount,
    };
    if filled {
        return Status::Fulfilled;
    }
    if row.cancellation_timestamp.is_some() {
        return Status::Cancelled;
    }
    if row.valid_to < now_unix {
        return Status::Expired;
    }
    let creation_died = row
        .last_valid_block_height
        .zip(block_height)
        .is_some_and(|(last_valid, height)| last_valid < height);
    if creation_died {
        return Status::Expired;
    }
    Status::Open
}

#[cfg(test)]
mod tests {
    use {super::*, database::byte_array::ByteArray};

    fn row() -> OrderRow {
        OrderRow {
            uid: ByteArray([0x11; 32]),
            owner: ByteArray([0x22; 32]),
            receiver: None,
            sell_token: ByteArray([0x33; 32]),
            buy_token: ByteArray([0x44; 32]),
            sell_token_account: ByteArray([0x55; 32]),
            buy_token_account: ByteArray([0x66; 32]),
            sell_amount: 1_000.into(),
            buy_amount: 500.into(),
            valid_to: 2_000,
            kind: OrderKind::Sell,
            partially_fillable: false,
            app_data: ByteArray([0x77; 32]),
            full_app_data: None,
            creation_timestamp: DateTime::from_timestamp(1_000, 0).unwrap(),
            order_pda: ByteArray([0x88; 32]),
            amount_withdrawn: 0.into(),
            amount_received: 0.into(),
            executed_fee: 0.into(),
            cancellation_timestamp: None,
            created_by_tx: None,
            cancelled_by_tx: None,
            last_valid_block_height: None,
        }
    }

    /// Base58 of 32 bytes of 0x23, precomputed so the wire literal is not
    /// the Display impl compared against itself.
    #[test]
    fn the_receiver_is_null_for_the_owner_and_base58_otherwise() {
        let json = serde_json::to_value(Order::new(row(), 1_500, None)).unwrap();
        assert_eq!(json["receiver"], serde_json::Value::Null);
        let named = OrderRow {
            receiver: Some(ByteArray([0x23; 32])),
            ..row()
        };
        let json = serde_json::to_value(Order::new(named, 1_500, None)).unwrap();
        assert_eq!(
            json["receiver"],
            "3NAM1YJMhSPvtAkmGTRABe1hYZN3aE2hZHKy3JZy9fHk"
        );
    }

    #[test]
    fn status_precedence() {
        assert_eq!(status(&row(), 1_500, None), Status::Open);
        assert_eq!(status(&row(), 2_001, None), Status::Expired);

        let filled = OrderRow {
            amount_withdrawn: 1_000.into(),
            ..row()
        };
        // A full fill outranks expiry.
        assert_eq!(status(&filled, 2_001, None), Status::Fulfilled);

        let filled_buy = OrderRow {
            kind: OrderKind::Buy,
            amount_received: 500.into(),
            ..row()
        };
        assert_eq!(status(&filled_buy, 1_500, None), Status::Fulfilled);

        let reclaimed_after_fill = OrderRow {
            cancellation_timestamp: Some(DateTime::from_timestamp(1_100, 0).unwrap()),
            amount_withdrawn: 1_000.into(),
            ..row()
        };
        // Reclaiming a filled order's PDA is cleanup, not a cancellation.
        assert_eq!(
            status(&reclaimed_after_fill, 1_500, None),
            Status::Fulfilled
        );

        let cancelled = OrderRow {
            cancellation_timestamp: Some(DateTime::from_timestamp(1_100, 0).unwrap()),
            ..row()
        };
        assert_eq!(status(&cancelled, 1_500, None), Status::Cancelled);
    }

    #[test]
    fn a_dead_creation_is_expired() {
        let pending = OrderRow {
            last_valid_block_height: Some(250),
            ..row()
        };
        // Alive while the chain is at or below the deadline, or unknown.
        assert_eq!(status(&pending, 1_500, Some(250)), Status::Open);
        assert_eq!(status(&pending, 1_500, None), Status::Open);
        assert_eq!(status(&pending, 1_500, Some(251)), Status::Expired);
        // A landed creation carries no deadline, whatever the chain height.
        assert_eq!(status(&row(), 1_500, Some(1_000)), Status::Open);

        let cancelled = OrderRow {
            cancellation_timestamp: Some(DateTime::from_timestamp(1_100, 0).unwrap()),
            ..pending
        };
        assert_eq!(status(&cancelled, 1_500, Some(251)), Status::Cancelled);
    }

    #[test]
    fn wire_format_is_stable() {
        let order = Order::new(row(), 1_500, None);
        let json = serde_json::to_value(&order).unwrap();
        assert_eq!(json["uid"], format!("0x{}", "11".repeat(32)));
        assert_eq!(json["sellAmount"], "1000");
        assert_eq!(json["executedSellAmount"], "0");
        assert_eq!(json["status"], "open");
        assert_eq!(json["kind"], "sell");
        assert_eq!(json["appData"], format!("0x{}", "77".repeat(32)));
        assert_eq!(json["fullAppData"], serde_json::Value::Null);
        assert_eq!(json["creationDate"], "1970-01-01T00:16:40Z");
        // Absent unless a sponsored creation is pending.
        assert!(json.get("lastValidBlockHeight").is_none());

        let pending = OrderRow {
            last_valid_block_height: Some(250),
            ..row()
        };
        let json = serde_json::to_value(Order::new(pending, 1_500, None)).unwrap();
        assert_eq!(json["lastValidBlockHeight"], 250);

        let registered = OrderRow {
            full_app_data: Some("{}".to_owned()),
            ..row()
        };
        let json = serde_json::to_value(Order::new(registered, 1_500, None)).unwrap();
        assert_eq!(json["fullAppData"], "{}");
    }

    /// The signatures are base58 of 64 bytes of 9 and of 7.
    #[test]
    fn only_a_cancelled_order_reports_its_cancellation() {
        let pending = serde_json::to_value(Order::new(row(), 1_500, None)).unwrap();
        assert!(pending.get("creationTxSignature").is_none());

        let created = OrderRow {
            created_by_tx: Some(ByteArray([9; 64])),
            ..row()
        };
        let json = serde_json::to_value(Order::new(created.clone(), 1_500, None)).unwrap();
        assert_eq!(
            json["creationTxSignature"],
            "BUguQsv2ZuHus54HAFzjdJHzZBkygAjKhEeYwSG19tUfUyvvz3worsdQCdAXDNjakJHioSiyxhFiDJrm8XpSXRA"
        );
        assert!(json.get("cancellationDate").is_none());
        assert!(json.get("cancellationTxSignature").is_none());

        let cancelled = OrderRow {
            cancellation_timestamp: Some(DateTime::from_timestamp(1_100, 0).unwrap()),
            cancelled_by_tx: Some(ByteArray([7; 64])),
            ..created
        };
        let json = serde_json::to_value(Order::new(cancelled.clone(), 1_500, None)).unwrap();
        assert_eq!(json["status"], "cancelled");
        assert_eq!(json["cancellationDate"], "1970-01-01T00:18:20Z");
        assert_eq!(
            json["cancellationTxSignature"],
            "99eUso3aSbE9tqGSTXzo3TLfKb9RkMTURrHKQ1K7Zh3BbeqPevr5E1iCbpTjqHuTFLtfxTTD5ekfVuZFzQyEQf8"
        );

        let rent_recovered = OrderRow {
            amount_withdrawn: 1_000.into(),
            ..cancelled
        };
        let json = serde_json::to_value(Order::new(rent_recovered, 1_500, None)).unwrap();
        assert_eq!(json["status"], "fulfilled");
        assert!(json.get("cancellationDate").is_none());
        assert!(json.get("cancellationTxSignature").is_none());
    }

    /// The fee is in the sell token, and with no signed fee the sell amount
    /// before fees is the executed sell amount.
    #[test]
    fn the_executed_fee_is_in_the_sell_token() {
        let filled = OrderRow {
            amount_withdrawn: 400.into(),
            executed_fee: 5.into(),
            ..row()
        };
        let json = serde_json::to_value(Order::new(filled, 1_500, None)).unwrap();
        assert_eq!(json["executedFee"], "5");
        assert_eq!(json["executedFeeToken"], json["sellToken"]);
        assert_eq!(json["executedSellAmountBeforeFees"], "400");
    }
}
