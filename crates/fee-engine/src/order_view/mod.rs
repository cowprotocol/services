//! The order as a rule sees it.

mod app_data;

pub use app_data::AppData;
use {
    self::app_data::app_data_view,
    cel::common::{
        types::{
            CelBool,
            CelDouble,
            CelInt,
            CelList,
            CelMap,
            CelMapKey,
            CelNull,
            CelString,
            CelUInt,
        },
        value::Val,
    },
    serde_json::Value,
    std::collections::HashMap,
};

/// An order as the host hands it to the engine: the API order plus the facts
/// the host computes for it.
#[derive(Debug, Clone, Copy)]
pub struct OrderView<'a> {
    pub order: &'a model::order::Order,
    /// The order's app data, which the host copies from the parsed document.
    pub app_data: &'a AppData,
    /// The partner fees of the app data. Rules do not see them; the engine
    /// caps them and returns them apart (`Evaluation::partner_fees`).
    pub partner_fees: &'a [crate::PartnerFee],
    /// Whether the limit price is inside the market price of the order's quote;
    /// false when the order has no quote. The engine trusts it as given.
    pub in_market: bool,
    /// Whether the host runs canonical batches. Without them a wait-for-CoW
    /// order trades as a regular order, so rules see its `waitForCow` false.
    pub canonical_batches: bool,
    /// The native prices of the order's tokens. The engine trusts them as
    /// given.
    pub native_prices: NativePrices,
}

/// The native prices of an order's tokens: native token atoms per token atom,
/// so `sellAmount * sellTokenNativePrice` is the sell amount in native atoms.
/// `None` when the host has no price for the token.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NativePrices {
    pub sell_token: Option<f64>,
    pub buy_token: Option<f64>,
}

/// The order as rules see it: every field a rule can read, with amounts and
/// native prices as doubles and hex in lowercase. Unset optional fields are
/// absent, not `null`. Execution state, settlement and legacy fields are left
/// out, and so is the quote: a quote request has none, so its fee could not
/// match.
pub(crate) fn order_view(
    OrderView {
        order,
        app_data,
        in_market,
        canonical_batches,
        native_prices,
        ..
    }: OrderView,
) -> Box<dyn Val> {
    let (data, meta) = (&order.data, &order.metadata);
    map([
        ("owner", text(hex(meta.owner.as_slice()))),
        ("creationDate", serialized(meta.creation_date)),
        ("sellToken", text(hex(data.sell_token.as_slice()))),
        ("buyToken", text(hex(data.buy_token.as_slice()))),
        ("receiver", text(hex(data.receiver.raw_bytes()))),
        ("sellAmount", number(data.sell_amount)),
        ("buyAmount", number(data.buy_amount)),
        ("kind", serialized(data.kind)),
        ("partiallyFillable", serialized(data.partially_fillable)),
        ("signingScheme", serialized(order.signature.scheme())),
        ("validTo", serialized(data.valid_to)),
        ("validFrom", serialized(meta.valid_from)),
        ("appData", Some(app_data_view(app_data))),
        ("fastPath", serialized(meta.fast_path)),
        (
            "waitForCow",
            serialized(meta.wait_for_cow && canonical_batches),
        ),
        ("inMarket", serialized(in_market)),
        ("sellTokenNativePrice", native_prices.sell_token.map(double)),
        ("buyTokenNativePrice", native_prices.buy_token.map(double)),
        (
            "ethflowData",
            meta.ethflow_data
                .as_ref()
                .map(|ethflow| map([("userValidTo", serialized(ethflow.user_valid_to))])),
        ),
    ])
}

/// A CEL map of the fields that are set: an unset option is absent, not
/// `null`, so `.?` and `has` both read it as missing.
fn map<const N: usize>(fields: [(&'static str, Option<Box<dyn Val>>); N]) -> Box<dyn Val> {
    let mut map = HashMap::with_capacity(N);
    for (name, value) in fields {
        if let Some(value) = value {
            map.insert(CelMapKey::from(name), value);
        }
    }
    Box::new(CelMap::from(map))
}

fn text(value: String) -> Option<Box<dyn Val>> {
    Some(Box::new(CelString::from(value)))
}

/// A field typed as its API JSON, e.g. an enum as its name; absent if `null`.
fn serialized(value: impl serde::Serialize) -> Option<Box<dyn Val>> {
    let value = serde_json::to_value(value).expect("order fields serialize");
    (!value.is_null()).then(|| cel_value(value))
}

/// JSON as the value CEL evaluates, typed as `Context::add_variable` types it.
/// Recursive: a field is as deep as its type.
fn cel_value(value: Value) -> Box<dyn Val> {
    match value {
        Value::Null => Box::new(CelNull),
        Value::Bool(value) => Box::new(CelBool::from(value)),
        Value::Number(number) => match (number.as_u64(), number.as_i64()) {
            (Some(value), _) => Box::new(CelUInt::from(value)),
            (None, Some(value)) => Box::new(CelInt::from(value)),
            (None, None) => Box::new(CelDouble::from(
                number.as_f64().expect("a JSON number is a double"),
            )),
        },
        Value::String(value) => Box::new(CelString::from(value)),
        Value::Array(values) => Box::new(CelList::from(
            values.into_iter().map(cel_value).collect::<Vec<_>>(),
        )),
        Value::Object(fields) => Box::new(CelMap::from(
            fields
                .into_iter()
                .map(|(name, value)| (CelMapKey::from(name), cel_value(value)))
                .collect::<HashMap<_, _>>(),
        )),
    }
}

fn hex(bytes: &[u8]) -> String {
    const_hex::encode_prefixed(bytes)
}

fn double(value: f64) -> Box<dyn Val> {
    Box::new(CelDouble::from(value))
}

/// A decimal amount as a double, rounded once from its plain text.
fn number(decimal: impl ToString) -> Option<Box<dyn Val>> {
    let number: f64 = decimal
        .to_string()
        .parse()
        .expect("decimals parse as doubles");
    Some(Box::new(CelDouble::from(number)))
}

fn is_hex(text: &str) -> bool {
    text.strip_prefix("0x").is_some_and(const_hex::check_raw)
}

/// Lowercases hex strings so they compare equal to the lowercased order view.
pub(crate) fn normalize(text: &str) -> String {
    if is_hex(text) {
        text.to_ascii_lowercase()
    } else {
        text.to_owned()
    }
}

/// A CEL value as JSON, for tests to compare the view with.
#[cfg(test)]
pub(crate) fn json(value: &dyn Val) -> Value {
    fn json(value: &cel::Value) -> Value {
        match value {
            cel::Value::Map(map) => map
                .map
                .iter()
                .map(|(name, value)| (name.to_string(), json(value)))
                .collect::<serde_json::Map<_, _>>()
                .into(),
            cel::Value::List(values) => values.iter().map(json).collect::<Vec<_>>().into(),
            cel::Value::String(value) => value.as_str().into(),
            cel::Value::Float(value) => (*value).into(),
            cel::Value::UInt(value) => (*value).into(),
            cel::Value::Int(value) => (*value).into(),
            cel::Value::Bool(value) => (*value).into(),
            cel::Value::Null => Value::Null,
            other => panic!("{other:?} is not in the view"),
        }
    }
    json(&cel::Value::try_from(value).unwrap())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy_primitives::{B256, U256, address},
        model::order::{
            EthflowData,
            OnchainOrderData,
            OnchainOrderPlacementError,
            OrderData,
            OrderMetadata,
            OrderQuote,
        },
        serde_json::json,
        std::collections::BTreeSet,
    };

    /// The view as JSON.
    fn order_view(order: OrderView) -> Value {
        json(super::order_view(order).as_ref())
    }

    #[test]
    fn order_view_uses_api_names_numbers_and_lowercase_hex() {
        let order = model::order::Order {
            metadata: OrderMetadata {
                owner: address!("0xAbCdEf0000000000000000000000000000000001"),
                ..Default::default()
            },
            data: OrderData {
                sell_amount: "1000000000000000000000".parse().unwrap(),
                ..Default::default()
            },
            ..Default::default()
        };
        let view = order_view(OrderView {
            order: &order,
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
        });

        assert_eq!(view["owner"], "0xabcdef0000000000000000000000000000000001");
        assert_eq!(view["sellAmount"], 1e21);
        assert_eq!(view["kind"], "buy");
        assert_eq!(view["inMarket"], false);
        assert!(view.get("class").is_none());
        assert_eq!(view["signingScheme"], "eip712");
        assert_eq!(view["fastPath"], false);
        assert_eq!(view["waitForCow"], false);
        assert!(view.get("quote").is_none());
    }

    #[test]
    fn wait_for_cow_needs_canonical_batches() {
        let wait_for_cow = |flag, canonical_batches| {
            let order = model::order::Order {
                metadata: OrderMetadata {
                    wait_for_cow: flag,
                    ..Default::default()
                },
                ..Default::default()
            };
            order_view(OrderView {
                order: &order,
                app_data: &AppData::default(),
                partner_fees: &[],
                in_market: false,
                canonical_batches,
                native_prices: Default::default(),
            })["waitForCow"]
                .clone()
        };
        assert_eq!(wait_for_cow(true, true), true);
        assert_eq!(wait_for_cow(true, false), false);
        assert_eq!(wait_for_cow(false, true), false);
    }

    /// An order with every option set, the view's fields at their fullest.
    fn fully_set_order() -> model::order::Order {
        model::order::Order {
            metadata: OrderMetadata {
                owner: address!("0xAbCdEf0000000000000000000000000000000001"),
                quote: Some(OrderQuote {
                    sell_amount: U256::from(10).pow(U256::from(21)),
                    gas_amount: "21000".parse().unwrap(),
                    gas_price: "1234.5".parse().unwrap(),
                    sell_token_price: "0.0000001".parse().unwrap(),
                    solver: address!("0x00000000000000000000000000000000000000aB"),
                    verified: true,
                    ..Default::default()
                }),
                available_balance: Some(U256::from(7)),
                gas_cost: Some(U256::from(8)),
                executed_sell_amount: 9u64.into(),
                ethflow_data: Some(EthflowData {
                    user_valid_to: 5,
                    refund_tx_hash: Some(B256::repeat_byte(0xab)),
                }),
                onchain_order_data: Some(OnchainOrderData {
                    sender: address!("0x00000000000000000000000000000000000000Cd"),
                    placement_error: Some(OnchainOrderPlacementError::ValidToTooFarInTheFuture),
                }),
                onchain_user: Some(address!("0x00000000000000000000000000000000000000Ef")),
                valid_from: Some(4),
                fast_path: true,
                wait_for_cow: true,
                ..Default::default()
            },
            data: OrderData {
                sell_token: address!("0x00000000000000000000000000000000000000aA"),
                receiver: address!("0x00000000000000000000000000000000000000bB").into(),
                sell_amount: U256::from(10).pow(U256::from(21)),
                buy_amount: U256::from(123_456_789),
                partially_fillable: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Fails unless `view` equals `api` up to the view's two conversions:
    /// decimal strings become doubles and hex strings become lowercase.
    fn assert_matches_api(view: &Value, api: &Value, path: &str) {
        match (view, api) {
            (Value::Object(fields), _) => {
                for (name, field) in fields {
                    assert_matches_api(field, &api[name], &format!("{path}.{name}"));
                }
            }
            (Value::Number(number), Value::String(text)) => {
                assert_eq!(number.as_f64(), text.parse().ok(), "{path}");
            }
            (_, Value::String(text)) => assert_eq!(*view, normalize(text), "{path}"),
            _ => assert_eq!(view, api, "{path}"),
        }
    }

    /// Every view field is the API field of the same name, so a rule author
    /// can read the API docs. The API lacks `inMarket` and the native prices,
    /// its `appData` is the hash, not the document, and its `waitForCow`
    /// ignores canonical batches.
    #[test]
    fn view_matches_the_api_json() {
        let order = fully_set_order();
        let mut view = order_view(OrderView {
            order: &order,
            app_data: &crate::rules::sample_app_data(),
            partner_fees: &[],
            in_market: true,
            canonical_batches: true,
            native_prices: crate::rules::sample_native_prices(),
        });
        let fields = view.as_object_mut().unwrap();
        fields.remove("inMarket");
        fields.remove("appData");
        fields.remove("sellTokenNativePrice");
        fields.remove("buyTokenNativePrice");
        assert_matches_api(&view, &serde_json::to_value(&order).unwrap(), "");
    }

    /// Every field of `view` as a dotted path, nested objects included, e.g.
    /// `ethflowData.userValidTo`.
    fn field_paths(view: &Value) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        if let Value::Object(fields) = view {
            for (name, field) in fields {
                paths.insert(name.clone());
                paths.extend(
                    field_paths(field)
                        .into_iter()
                        .map(|path| format!("{name}.{path}")),
                );
            }
        }
        paths
    }

    /// The view holds the rule fields and nothing else: no execution state,
    /// settlement or legacy field, and unset options are absent.
    #[test]
    fn view_holds_only_rule_fields() {
        let view = order_view(OrderView {
            order: &fully_set_order(),
            app_data: &crate::rules::sample_app_data(),
            partner_fees: &[],
            in_market: true,
            canonical_batches: true,
            native_prices: crate::rules::sample_native_prices(),
        });

        let fields: BTreeSet<&str> = view
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            fields,
            BTreeSet::from([
                "owner",
                "creationDate",
                "sellToken",
                "buyToken",
                "receiver",
                "sellAmount",
                "buyAmount",
                "kind",
                "partiallyFillable",
                "signingScheme",
                "validTo",
                "validFrom",
                "appData",
                "fastPath",
                "waitForCow",
                "inMarket",
                "sellTokenNativePrice",
                "buyTokenNativePrice",
                "ethflowData",
            ])
        );
        assert_eq!(view["waitForCow"], true);
        assert_eq!(view["ethflowData"], json!({ "userValidTo": 5 }));
        assert_eq!(view["validFrom"], 4);
    }

    /// The full sample order that validates rules reaches every field, nested
    /// ones included, so that no valid rule fails on a missing key.
    #[test]
    fn sample_order_view_has_every_field() {
        let view = |order| {
            order_view(OrderView {
                order,
                app_data: &crate::rules::sample_app_data(),
                partner_fees: &[],
                in_market: false,
                canonical_batches: false,
                native_prices: crate::rules::sample_native_prices(),
            })
        };
        assert_eq!(
            field_paths(&view(&crate::rules::full_sample_order(chrono::Utc::now()))),
            field_paths(&view(&fully_set_order())),
        );
    }

    #[test]
    fn unset_nested_options_are_absent() {
        let order = model::order::Order {
            metadata: OrderMetadata {
                ethflow_data: Some(EthflowData::default()),
                ..Default::default()
            },
            ..Default::default()
        };
        let view = order_view(OrderView {
            order: &order,
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
        });

        assert_eq!(view["ethflowData"], json!({ "userValidTo": 0 }));
    }

    #[test]
    fn cel_value_is_typed_like_the_serialized_view() {
        let view = order_view(OrderView {
            order: &crate::rules::full_sample_order(chrono::Utc::now()),
            app_data: &crate::rules::sample_app_data(),
            partner_fees: &[],
            in_market: true,
            canonical_batches: true,
            native_prices: Default::default(),
        });
        // An array and a negative number, which the view has none of.
        let view = json!({ "order": view, "others": [-1, null] });
        assert_eq!(
            cel::Value::try_from(cel_value(view.clone()).as_ref()).unwrap(),
            cel::to_value(&view).unwrap()
        );
    }

    /// The README's sample order has every field of the view, no more.
    #[test]
    fn readme_sample_has_every_field() {
        let readme = include_str!("../../README.md");
        let section = &readme[readme.find("### `order`").unwrap()..];
        let sample = section.split("```json\n").nth(1).unwrap();
        let sample: Value = serde_json::from_str(sample.split("```").next().unwrap()).unwrap();
        let view = order_view(OrderView {
            order: &fully_set_order(),
            app_data: &crate::rules::sample_app_data(),
            partner_fees: &[],
            in_market: true,
            canonical_batches: true,
            native_prices: crate::rules::sample_native_prices(),
        });
        assert_eq!(field_paths(&sample), field_paths(&view));
    }

    #[test]
    fn native_prices_are_doubles_and_absent_when_unknown() {
        let view = |native_prices| {
            order_view(OrderView {
                order: &model::order::Order::default(),
                app_data: &AppData::default(),
                partner_fees: &[],
                in_market: false,
                canonical_batches: false,
                native_prices,
            })
        };
        let known = view(NativePrices {
            sell_token: Some(3.3e8),
            buy_token: Some(1.),
        });
        assert_eq!(known["sellTokenNativePrice"], 3.3e8);
        assert_eq!(known["buyTokenNativePrice"], 1.);
        let unknown = view(NativePrices {
            sell_token: None,
            buy_token: Some(1.),
        });
        assert!(unknown.get("sellTokenNativePrice").is_none());
        assert_eq!(unknown["buyTokenNativePrice"], 1.);
    }

    #[test]
    fn normalizes_only_hex() {
        assert_eq!(normalize("0xAB"), "0xab");
        assert_eq!(normalize("Acme"), "Acme");
        assert_eq!(normalize("0x"), "0x");
        assert_eq!(normalize("0xzz"), "0xzz");
    }
}
