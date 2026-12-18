use {
    crate::{AppDataHash, Hooks, app_data_hash::hash_full_app_data},
    alloy_primitives::{Address, U256},
    anyhow::{Result, anyhow},
    bytes_hex::BytesHex,
    moka::sync::Cache,
    number::serialization::HexOrDecimalU256,
    serde::{Deserialize, Deserializer, Serialize, Serializer, de},
    serde_with::serde_as,
    std::{
        fmt::{self, Display},
        marker::PhantomData,
        slice::Iter,
    },
};

/// The minimum valid empty app data JSON string.
pub const EMPTY: &str = "{}";

#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedAppData {
    pub hash: AppDataHash,
    pub document: String,
    pub protocol: ProtocolAppData,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(
    any(test, feature = "test_helpers"),
    derive(Serialize),
    serde(into = "RawProtocolAppData")
)]
#[serde(try_from = "RawProtocolAppData")]
pub struct ProtocolAppData {
    pub hooks: Hooks,
    pub signer: Option<Address>,
    pub replaced_order: Option<ReplacedOrder>,
    pub partner_fee: PartnerFees,
    pub flashloan: Option<Flashloan>,
    pub wrappers: Vec<WrapperCall>,
    pub execution_mode: ExecutionMode,
}

/// How an order becomes solvable. The variants are mutually exclusive by
/// construction, so at most one of `enableFastPath`, `validFrom` and
/// `enableWaitForCow` can be set.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ExecutionMode {
    /// Join the regular batch auction, solvable immediately.
    #[default]
    RegularAuction,
    /// Only become solvable at this UNIX timestamp.
    ValidFrom(u32),
    /// Out-of-competition ("fast path") execution.
    FastPath,
    /// Hold the order back to give it a chance to be matched with a
    /// counterparty (a CoW) instead of being settled against on-chain
    /// liquidity right away.
    WaitForCow,
}

/// Contains information to hint at how a solver could make
/// use of flashloans to settle the associated order.
/// Since using flashloans introduces a bunch of complexities
/// all these hints are not binding for the solver.
#[serde_as]
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct Flashloan {
    /// Which contract to request the flashloan from.
    pub liquidity_provider: Address,
    /// Which helper contract should be used to request
    /// the flashloan with.
    pub protocol_adapter: Address,
    /// Who should receive the borrowed tokens.
    pub receiver: Address,
    /// Which token to flashloan.
    pub token: Address,
    /// How much of the token to flashloan.
    #[serde_as(as = "HexOrDecimalU256")]
    pub amount: U256,
}

/// Contains information about wrapper contracts
#[serde_as]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct WrapperCall {
    /// The address of the wrapper contract.
    pub address: Address,
    /// Additional calldata to be passed to the wrapper contract.
    #[serde_as(as = "BytesHex")]
    pub data: Vec<u8>,
    /// Declares whether this wrapper (and its data) needs to be included
    /// unmodified in a solution containing this order.
    #[serde(default)]
    pub is_omittable: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Serialize))]
pub struct ReplacedOrder {
    pub uid: OrderUid,
}

/// A fee an integrator asks for, paid to `recipient`. Generic over the
/// recipient because its address form is the chain's.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Serialize))]
pub struct PartnerFee<Recipient = Address> {
    #[serde(flatten)]
    pub policy: FeePolicy,
    pub recipient: Recipient,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeePolicy {
    /// Fees should be captured from the difference between execution price
    /// and the orders' limit price (i.e. improvement over the price signed
    /// by the user).
    Surplus {
        /// How many bps of surplus should be captured as fees.
        bps: u64,
        /// How many bps of the total volume may be captured at most. Under some
        /// conditions there can be a lot of surplus so to not charge egrigious
        /// amounts there is a cap. Note that there is also a cap enforced by
        /// the protocol so effectively the partner can only lower the
        /// limit here.
        max_volume_bps: u64,
    },
    /// Fees should be captured from the difference between execution price
    /// and the price of the order's reference quote (i.e. improvement over the
    /// promised price).
    PriceImprovement {
        /// How many bps of surplus should be captured as fees.
        bps: u64,
        /// How many bps of the total volume may be captured at most. Under some
        /// conditions there can be a lot of surplus so to not charge egrigious
        /// amounts there is a cap. Note that there is also a cap enforced by
        /// the protocol so effectively the partner can only lower the
        /// limit here.
        max_volume_bps: u64,
    },
    /// Fees should be captured from an order's entire volume.
    /// In that case an order's execution must be so much better that
    /// taking a cut from the volume will not end up violating the
    /// order's limit price.
    Volume { bps: u64 },
}

impl Default for FeePolicy {
    fn default() -> Self {
        Self::Volume { bps: 0 }
    }
}

impl<'de> Deserialize<'de> for FeePolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // The untagged enum does not provide enough information when
        // deserialization fails since it thinks that any unknown or
        // mismatched fields are just an issue with the enum variant
        // which the error will reflect — something among the lines of
        // "did not match any variant of the untagged enum" This is an
        // hacky way of ensuring we get proper behavior when failing to
        // deserialize numbers, for example, when users send bps as floats
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct FeePolicyDeserializer {
            surplus_bps: Option<u64>,
            max_volume_bps: Option<u64>,
            price_improvement_bps: Option<u64>,
            volume_bps: Option<u64>,
            bps: Option<u64>,
        }

        match FeePolicyDeserializer::deserialize(deserializer)? {
            FeePolicyDeserializer {
                surplus_bps: Some(surplus_bps),
                max_volume_bps: Some(max_volume_bps),
                price_improvement_bps: None,
                volume_bps: None,
                bps: None,
            } => Ok(FeePolicy::Surplus {
                bps: surplus_bps,
                max_volume_bps,
            }),
            FeePolicyDeserializer {
                surplus_bps: None,
                max_volume_bps: Some(max_volume_bps),
                price_improvement_bps: Some(price_improvement_bps),
                volume_bps: None,
                bps: None,
            } => Ok(FeePolicy::PriceImprovement {
                bps: price_improvement_bps,
                max_volume_bps,
            }),
            FeePolicyDeserializer {
                surplus_bps: None,
                max_volume_bps: None,
                price_improvement_bps: None,
                volume_bps: Some(volume_bps),
                bps: None,
            } => Ok(FeePolicy::Volume { bps: volume_bps }),
            FeePolicyDeserializer {
                surplus_bps: None,
                max_volume_bps: None,
                price_improvement_bps: None,
                volume_bps: None,
                bps: Some(bps),
            } => Ok(FeePolicy::Volume { bps }),
            _ => Err(serde::de::Error::custom("unknown fee policy format")),
        }
    }
}

#[cfg(any(test, feature = "test_helpers"))]
impl serde::Serialize for FeePolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        enum Helper {
            Surplus {
                surplus_bps: u64,
                max_volume_bps: u64,
            },
            PriceImprovement {
                price_improvement_bps: u64,
                max_volume_bps: u64,
            },
            Volume {
                volume_bps: u64,
            },
        }

        let helper = match self {
            Self::Volume { bps } => Helper::Volume { volume_bps: *bps },
            Self::Surplus {
                bps,
                max_volume_bps,
            } => Helper::Surplus {
                surplus_bps: *bps,
                max_volume_bps: *max_volume_bps,
            },
            Self::PriceImprovement {
                bps,
                max_volume_bps,
            } => Helper::PriceImprovement {
                price_improvement_bps: *bps,
                max_volume_bps: *max_volume_bps,
            },
        };

        helper.serialize(serializer)
    }
}

#[derive(Clone)]
pub struct Validator {
    /// App data size limit (in bytes).
    size_limit: usize,
}

#[cfg(any(test, feature = "test_helpers"))]
impl Default for Validator {
    fn default() -> Self {
        Self { size_limit: 8192 }
    }
}

impl Validator {
    /// Creates a new app data [`Validator`] with the provided app data
    /// `size_limit` (in bytes).
    pub fn new(size_limit: usize) -> Self {
        Self { size_limit }
    }

    /// Returns the app data size limit (in bytes).
    pub fn size_limit(&self) -> usize {
        self.size_limit
    }

    /// Parses and validates the provided app data bytes, returns the validated
    ///
    /// Valid app data is considered to be:
    /// 1. Below or equal to [`Validator::size_limit`] in size.
    /// 2. A valid JSON & app data object.
    pub fn validate(&self, full_app_data: &[u8]) -> Result<ValidatedAppData> {
        if full_app_data.len() > self.size_limit {
            return Err(anyhow!(
                "app data has byte size {} which is larger than limit {}",
                full_app_data.len(),
                self.size_limit
            ));
        }

        let document = String::from_utf8(full_app_data.to_vec())?;
        let protocol = parse(full_app_data)?;

        Ok(ValidatedAppData {
            hash: AppDataHash(hash_full_app_data(full_app_data)),
            document,
            protocol,
        })
    }
}

pub fn parse(full_app_data: &[u8]) -> Result<ProtocolAppData, serde_json::Error> {
    let root = serde_json::from_slice::<Root>(full_app_data)?;
    Ok(root
        .metadata
        .or_else(|| root.backend.map(ProtocolAppData::from))
        // If the key doesn't exist, default. Makes life easier for API
        // consumers, who don't care about protocol app data.
        .unwrap_or_default())
}

/// The wire form of [`ProtocolAppData`], mirroring the flat JSON `metadata`
/// object one-to-one. It exists because `enableFastPath`, `validFrom` and
/// `enableWaitForCow` arrive as independent JSON fields but are modelled as one
/// [`ExecutionMode`]: serde deserializes into this struct, then
/// [`ProtocolAppData::try_from`] collapses the fields into the enum and rejects
/// any order that tries to set more than one of them.
#[derive(Default, Deserialize)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Clone, Serialize))]
#[serde(rename_all = "camelCase")]
struct RawProtocolAppData {
    #[serde(default)]
    hooks: Hooks,
    signer: Option<Address>,
    replaced_order: Option<ReplacedOrder>,
    #[serde(default)]
    partner_fee: PartnerFees,
    flashloan: Option<Flashloan>,
    #[serde(default)]
    wrappers: Vec<WrapperCall>,
    #[serde(default)]
    enable_fast_path: bool,
    valid_from: Option<u32>,
    #[serde(default)]
    enable_wait_for_cow: bool,
}

impl TryFrom<RawProtocolAppData> for ProtocolAppData {
    type Error = &'static str;

    fn try_from(raw: RawProtocolAppData) -> Result<Self, Self::Error> {
        let execution_mode = match (
            raw.enable_fast_path,
            raw.valid_from,
            raw.enable_wait_for_cow,
        ) {
            (false, None, false) => ExecutionMode::RegularAuction,
            (true, None, false) => ExecutionMode::FastPath,
            (false, Some(valid_from), false) => ExecutionMode::ValidFrom(valid_from),
            (false, None, true) => ExecutionMode::WaitForCow,
            _ => {
                return Err(
                    "`enableFastPath`, `validFrom` and `enableWaitForCow` are mutually exclusive",
                );
            }
        };
        Ok(Self {
            hooks: raw.hooks,
            signer: raw.signer,
            replaced_order: raw.replaced_order,
            partner_fee: raw.partner_fee,
            flashloan: raw.flashloan,
            wrappers: raw.wrappers,
            execution_mode,
        })
    }
}

impl From<ProtocolAppData> for RawProtocolAppData {
    fn from(protocol: ProtocolAppData) -> Self {
        let (enable_fast_path, valid_from, enable_wait_for_cow) = match protocol.execution_mode {
            ExecutionMode::RegularAuction => (false, None, false),
            ExecutionMode::FastPath => (true, None, false),
            ExecutionMode::ValidFrom(valid_from) => (false, Some(valid_from), false),
            ExecutionMode::WaitForCow => (false, None, true),
        };
        Self {
            hooks: protocol.hooks,
            signer: protocol.signer,
            replaced_order: protocol.replaced_order,
            partner_fee: protocol.partner_fee,
            flashloan: protocol.flashloan,
            wrappers: protocol.wrappers,
            enable_fast_path,
            valid_from,
            enable_wait_for_cow,
        }
    }
}

/// Extracts the `appCode` from a full app-data document, if present.
///
/// `appCode` sits at the document root, next to (not inside) the protocol
/// `metadata`, so it is not part of [`ProtocolAppData`] and callers that want
/// it — e.g. for analytics — parse it separately with this helper. Returns
/// `None` for absent or malformed app data.
pub fn app_code(full_app_data: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct AppCode {
        #[serde(rename = "appCode")]
        app_code: Option<String>,
    }

    serde_json::from_slice::<AppCode>(full_app_data)
        .ok()?
        .app_code
}

/// Returns the app-data document that `full_app_data` was built from before
/// the wrapper at `index` of `metadata.wrappers` was added to it.
///
/// The wrapper's entry is removed. If that empties `metadata.wrappers`, the
/// key is removed too, so a document that had no wrappers before round-trips
/// to the same bytes, as long as it had a `metadata` object (an empty one
/// stays). The result is serialized canonically: object keys
/// sorted and no insignificant whitespace. Clients that commit to this
/// document's hash must hash exactly these bytes.
///
/// Returns `None` if the document isn't JSON or has no wrapper at `index` in
/// `metadata.wrappers`.
pub fn without_wrapper(full_app_data: &[u8], index: usize) -> Option<String> {
    let mut root: serde_json::Value = serde_json::from_slice(full_app_data).ok()?;
    let metadata = root.get_mut("metadata")?.as_object_mut()?;
    let wrappers = metadata.get_mut("wrappers")?.as_array_mut()?;
    if index >= wrappers.len() {
        return None;
    }
    wrappers.remove(index);
    if wrappers.is_empty() {
        metadata.remove("wrappers");
    }
    serde_json::to_string(&sort_keys(root)).ok()
}

/// Rebuilds every object in `value` with its keys inserted in sorted order.
///
/// `serde_json::Map` is already sorted unless something in the build enables
/// serde_json's `preserve_order` feature. This makes the output independent
/// of that feature.
fn sort_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, sort_keys(value)))
                    .collect(),
            )
        }
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(sort_keys).collect())
        }
        other => other,
    }
}

/// The root app data JSON object.
///
/// App data JSON is organised in an object of the form
///
/// ```text
/// {
///     "metadata": {}
/// }
/// ```
///
/// Where the protocol-relevant app-data fields appear in the `metadata` object
/// along side other valid metadata fields. For example:
///
/// ```text
/// {
///     "version": "0.9.0",
///     "appCode": "CoW Swap",
///     "environment": "barn",
///     "metadata": {
///         "quote": {
///             "slippageBps": "50"
///         },
///         "hooks": {
///             "pre": [
///                 {
///                     "target": "0x0000000000000000000000000000000000000000",
///                     "callData": "0x",
///                     "gasLimit": "21000"
///                 }
///             ]
///         }
///     }
/// }
/// ```
///
/// For more detailed information on the schema, see:
/// <https://github.com/cowprotocol/app-data>.
#[derive(Deserialize)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Clone, Serialize))]
pub struct Root {
    metadata: Option<ProtocolAppData>,
    /// DEPRECATED. The `backend` field was originally specified to contain all
    /// protocol-specific app data (such as hooks). However, after releasing
    /// hooks, we decided to move the fields to the existing `metadata` field.
    /// However, in order to not break existing integrations, we allow using the
    /// `backend` field for specifying hooks.
    backend: Option<BackendAppData>,
}

impl Root {
    pub fn new(metadata: Option<ProtocolAppData>) -> Self {
        Self {
            metadata,
            backend: None,
        }
    }

    pub fn wrappers(&self) -> &[WrapperCall] {
        self.metadata
            .as_ref()
            .map(|metadata| metadata.wrappers.as_slice())
            .unwrap_or_default()
    }
}

/// Caches whether a given app data document contains wrappers, keyed by
/// hash. This avoids re-parsing the same JSON across orders and auction
/// cycles. We're using the default TinyLFU eviction policy, but the capacity is
/// large enough that we don't expect eviction to be a problem in practice, but
/// we limit the size to prevent potential memory exhaustion attacks.
pub struct WrapperCache(Cache<AppDataHash, bool>);

impl WrapperCache {
    pub fn new(capacity: u64) -> Self {
        Self(Cache::new(capacity))
    }

    /// Returns `true` if order appData contains non-empty wrappers
    pub fn has_wrappers(&self, hash: &AppDataHash, document: Option<&str>) -> bool {
        if let Some(cached) = self.0.get(hash) {
            return cached;
        }
        // Without the document nothing is known about the hash yet, so don't
        // cache: the document may be uploaded later.
        let Some(doc) = document else {
            return false;
        };
        let result = serde_json::from_str::<Root>(doc)
            .ok()
            .and_then(|root| root.metadata)
            .is_some_and(|m| !m.wrappers.is_empty());
        self.0.insert(*hash, result);
        result
    }
}

// uid as 56 bytes: 32 for orderDigest, 20 for ownerAddress and 4 for validTo
#[derive(Clone, Copy, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub struct OrderUid(pub [u8; 56]);

impl Display for OrderUid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut bytes = [0u8; 2 + 56 * 2];
        bytes[..2].copy_from_slice(b"0x");
        // Unwrap because the length is always correct.
        const_hex::encode_to_slice(self.0.as_slice(), &mut bytes[2..]).unwrap();
        // Unwrap because the string is always valid utf8.
        let str = std::str::from_utf8(&bytes).unwrap();
        f.write_str(str)
    }
}

impl fmt::Debug for OrderUid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl Default for OrderUid {
    fn default() -> Self {
        Self([0u8; 56])
    }
}

impl Serialize for OrderUid {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut buffer = const_hex::Buffer::<56, true>::new();
        serializer.serialize_str(buffer.format(&self.0))
    }
}

impl<'de> Deserialize<'de> for OrderUid {
    fn deserialize<D>(deserializer: D) -> Result<OrderUid, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor {}
        impl de::Visitor<'_> for Visitor {
            type Value = OrderUid;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(formatter, "an uid with orderDigest_owner_validTo")
            }

            fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                let s = s.strip_prefix("0x").ok_or_else(|| {
                    de::Error::custom(format!(
                        "{s:?} can't be decoded as hex uid because it does not start with '0x'"
                    ))
                })?;
                let mut value = [0u8; 56];
                const_hex::decode_to_slice(s, value.as_mut()).map_err(|err| {
                    de::Error::custom(format!("failed to decode {s:?} as hex uid: {err}"))
                })?;
                Ok(OrderUid(value))
            }
        }

        deserializer.deserialize_str(Visitor {})
    }
}

/// A list containing all the partner fees
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    any(test, feature = "test_helpers"),
    derive(Serialize),
    serde(transparent)
)]
pub struct PartnerFees<Recipient = Address>(pub(crate) Vec<PartnerFee<Recipient>>);

impl<Recipient> PartnerFees<Recipient> {
    pub fn iter(&self) -> Iter<'_, PartnerFee<Recipient>> {
        self.0.iter()
    }
}

impl<Recipient> Default for PartnerFees<Recipient> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<'de, Recipient: Deserialize<'de>> Deserialize<'de> for PartnerFees<Recipient> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PartnerFeesVisitor<Recipient>(PhantomData<Recipient>);

        impl<'de, Recipient: Deserialize<'de>> de::Visitor<'de> for PartnerFeesVisitor<Recipient> {
            type Value = PartnerFees<Recipient>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a single partner fee object or an array of partner fees")
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let fee = PartnerFee::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(PartnerFees(vec![fee]))
            }

            fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let fees = Vec::<PartnerFee<Recipient>>::deserialize(
                    de::value::SeqAccessDeserializer::new(seq),
                )?;
                Ok(PartnerFees(fees))
            }
        }

        deserializer.deserialize_any(PartnerFeesVisitor(PhantomData))
    }
}

/// The legacy `backend` app data object.
#[derive(Debug, Default, Deserialize)]
#[cfg_attr(any(test, feature = "test_helpers"), derive(Clone, Serialize))]
struct BackendAppData {
    #[serde(default)]
    pub hooks: Hooks,
}

impl From<BackendAppData> for ProtocolAppData {
    fn from(value: BackendAppData) -> Self {
        Self {
            hooks: value.hooks,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::Hook};

    macro_rules! assert_app_data {
        ($s:expr_2021, $e:expr_2021 $(,)?) => {{
            let s = $s;
            let a = Validator::default().validate(s.as_ref()).unwrap();
            assert_eq!(a.protocol, $e);
        }};
    }

    #[test]
    fn empty_is_valid() {
        assert_app_data!(EMPTY, ProtocolAppData::default());
    }

    #[test]
    fn fast_path() {
        assert_app_data!(
            r#"{ "metadata": { "enableFastPath": true } }"#,
            ProtocolAppData {
                execution_mode: ExecutionMode::FastPath,
                ..Default::default()
            },
        );
    }

    #[test]
    fn valid_from() {
        assert_app_data!(
            r#"{ "metadata": { "validFrom": 1700000000 } }"#,
            ProtocolAppData {
                execution_mode: ExecutionMode::ValidFrom(1_700_000_000),
                ..Default::default()
            },
        );
    }

    #[test]
    fn wait_for_cow() {
        assert_app_data!(
            r#"{ "metadata": { "enableWaitForCow": true } }"#,
            ProtocolAppData {
                execution_mode: ExecutionMode::WaitForCow,
                ..Default::default()
            },
        );
    }

    #[test]
    fn explicitly_disabled_flags_are_regular_auction() {
        assert_app_data!(
            r#"{ "metadata": { "enableFastPath": false, "enableWaitForCow": false } }"#,
            ProtocolAppData::default(),
        );
    }

    #[test]
    fn execution_mode_round_trips_through_serialization() {
        for execution_mode in [
            ExecutionMode::RegularAuction,
            ExecutionMode::FastPath,
            ExecutionMode::ValidFrom(1_700_000_000),
            ExecutionMode::WaitForCow,
        ] {
            let protocol = ProtocolAppData {
                execution_mode,
                ..Default::default()
            };
            let json = serde_json::to_string(&protocol).unwrap();
            let parsed: ProtocolAppData = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, protocol);
        }
    }

    #[test]
    fn extracts_app_code() {
        assert_eq!(
            app_code(br#"{"appCode": "CoW Swap", "version": "0.9.0"}"#),
            Some("CoW Swap".to_string()),
        );
        assert_eq!(app_code(EMPTY.as_bytes()), None);
        assert_eq!(app_code(br#"{"version": "0.9.0"}"#), None);
        assert_eq!(app_code(b"not json"), None);
    }

    #[test]
    fn examples() {
        assert_app_data!(
            r#"
                {
                    "appCode": "CoW Swap",
                    "environment": "production",
                    "version": "0.9.0"
                }
            "#,
            ProtocolAppData::default(),
        );

        assert_app_data!(
            r#"
                {
                    "appCode": "CoW Swap",
                    "environment": "production",
                    "metadata": {
                        "quote": {
                            "slippageBips": "50"
                        },
                        "orderClass": {
                            "orderClass": "market"
                        }
                    },
                    "version": "0.9.0"
                }
            "#,
            ProtocolAppData::default(),
        );

        assert_app_data!(
            r#"
                {
                    "appCode": "CoW Swap",
                    "environment": "production",
                    "metadata": {
                        "quote": {
                            "slippageBips": "50"
                        },
                        "orderClass": {
                            "orderClass": "market"
                        },
                        "hooks": {
                            "pre": [
                                {
                                    "target": "0x0000000000000000000000000000000000000000",
                                    "callData": "0x",
                                    "gasLimit": "0"
                                }
                            ],
                            "post": [
                                {
                                    "target": "0x0101010101010101010101010101010101010101",
                                    "callData": "0x01",
                                    "gasLimit": "1"
                                },
                                {
                                    "target": "0x0202020202020202020202020202020202020202",
                                    "callData": "0x0202",
                                    "gasLimit": "2"
                                }
                            ]
                        }
                    },
                    "version": "0.9.0"
                }
            "#,
            ProtocolAppData {
                hooks: Hooks {
                    pre: vec![Hook {
                        target: Address::from_slice(&[0; 20]),
                        call_data: vec![],
                        gas_limit: 0,
                    }],
                    post: vec![
                        Hook {
                            target: Address::from_slice(&[1; 20]),
                            call_data: vec![1],
                            gas_limit: 1
                        },
                        Hook {
                            target: Address::from_slice(&[2; 20]),
                            call_data: vec![2, 2],
                            gas_limit: 2,
                        },
                    ],
                },
                ..Default::default()
            },
        );

        assert_app_data!(
            r#"
                {
                    "appCode": "CoW Swap",
                    "environment": "production",
                    "metadata": {
                        "signer": "0x4242424242424242424242424242424242424242"
                    },
                    "version": "0.9.0"
                }
            "#,
            ProtocolAppData {
                signer: Some(Address::from_slice(&[0x42; 20])),
                ..Default::default()
            },
        );

        assert_app_data!(
            r#"
                {
                    "appCode": "CoW Swap",
                    "environment": "production",
                    "metadata": {
                        "quote": {
                            "slippageBips": "50"
                        },
                        "orderClass": {
                            "orderClass": "market"
                        },
                        "partnerFee": {
                            "bps": 100,
                            "recipient": "0x0202020202020202020202020202020202020202"
                        }
                    },
                    "version": "0.9.0"
                }
            "#,
            ProtocolAppData {
                partner_fee: PartnerFees(vec![PartnerFee {
                    policy: FeePolicy::Volume { bps: 100 },
                    recipient: Address::from_slice(&[2; 20]),
                }]),
                ..Default::default()
            },
        );

        assert_app_data!(
            r#"
                {
                    "appCode": "CoW Swap",
                    "environment": "production",
                    "metadata": {
                        "quote": {
                            "slippageBips": "50"
                        },
                        "orderClass": {
                            "orderClass": "market"
                        },
                        "partnerFee": [
                            {
                                "bps": 100,
                                "recipient": "0x0202020202020202020202020202020202020202"
                            },
                            {
                                "volumeBps": 1000,
                                "recipient": "0x0101010101010101010101010101010101010101"
                            },
                            {
                                "surplusBps": 100,
                                "maxVolumeBps": 100,
                                "recipient": "0x0101010101010101010101010101010101010101"
                            },
                            {
                                "priceImprovementBps": 100,
                                "maxVolumeBps": 100,
                                "recipient": "0x0101010101010101010101010101010101010101"
                            }
                        ]
                    },
                    "version": "0.9.0"
                }
            "#,
            ProtocolAppData {
                partner_fee: PartnerFees(vec![
                    // this one was parsed from the old format for volume fees
                    PartnerFee {
                        policy: FeePolicy::Volume { bps: 100 },
                        recipient: Address::from_slice(&[2; 20]),
                    },
                    // this one is using the new format
                    PartnerFee {
                        policy: FeePolicy::Volume { bps: 1000 },
                        recipient: Address::from_slice(&[1; 20]),
                    },
                    PartnerFee {
                        policy: FeePolicy::Surplus {
                            bps: 100,
                            max_volume_bps: 100
                        },
                        recipient: Address::from_slice(&[1; 20]),
                    },
                    PartnerFee {
                        policy: FeePolicy::PriceImprovement {
                            bps: 100,
                            max_volume_bps: 100
                        },
                        recipient: Address::from_slice(&[1; 20]),
                    },
                ]),
                ..Default::default()
            },
        );
    }

    #[test]
    fn legacy() {
        assert_app_data!(
            r#"
                {
                    "backend": {
                        "hooks": {
                            "pre": [
                                {
                                    "target": "0x0000000000000000000000000000000000000000",
                                    "callData": "0x",
                                    "gasLimit": "0"
                                }
                            ],
                            "post": [
                                {
                                    "target": "0x0101010101010101010101010101010101010101",
                                    "callData": "0x01",
                                    "gasLimit": "1"
                                },
                                {
                                    "target": "0x0202020202020202020202020202020202020202",
                                    "callData": "0x0202",
                                    "gasLimit": "2"
                                }
                            ]
                        }
                    }
                }
            "#,
            ProtocolAppData {
                hooks: Hooks {
                    pre: vec![Hook {
                        target: Address::from_slice(&[0; 20]),
                        call_data: vec![],
                        gas_limit: 0,
                    }],
                    post: vec![
                        Hook {
                            target: Address::from_slice(&[1; 20]),
                            call_data: vec![1],
                            gas_limit: 1
                        },
                        Hook {
                            target: Address::from_slice(&[2; 20]),
                            call_data: vec![2, 2],
                            gas_limit: 2,
                        },
                    ],
                },
                ..Default::default()
            },
        );

        // Note that if `metadata` is specified, then the `backend` field is
        // ignored.
        assert_app_data!(
            r#"
                {
                    "metadata": {},
                    "backend": {
                        "hooks": {
                            "pre": [
                                {
                                    "target": "0x0000000000000000000000000000000000000000",
                                    "callData": "0x",
                                    "gasLimit": "0"
                                }
                            ]
                        }
                    }
                }
            "#,
            ProtocolAppData::default(),
        );
    }

    #[test]
    fn without_wrapper_removes_only_wrapper_and_sorts_keys() {
        let full = r#"{
            "version": "1.1.0",
            "metadata": {
                "wrappers": [
                    {"address": "0x00000000000000000000000000000000000000aa", "data": "0x01"},
                    {"address": "0x00000000000000000000000000000000000000bb", "data": "0x02"}
                ],
                "hooks": {"pre": []}
            },
            "appCode": "test"
        }"#;
        assert_eq!(
            without_wrapper(full.as_bytes(), 0).unwrap(),
            r#"{"appCode":"test","metadata":{"hooks":{"pre":[]},"wrappers":[{"address":"0x00000000000000000000000000000000000000bb","data":"0x02"}]},"version":"1.1.0"}"#,
        );
        assert_eq!(
            without_wrapper(full.as_bytes(), 1).unwrap(),
            r#"{"appCode":"test","metadata":{"hooks":{"pre":[]},"wrappers":[{"address":"0x00000000000000000000000000000000000000aa","data":"0x01"}]},"version":"1.1.0"}"#,
        );
    }

    #[test]
    fn without_wrapper_drops_emptied_wrappers_key() {
        let full = r#"{"metadata":{"wrappers":[{"address":"0x00000000000000000000000000000000000000aa","data":"0x"}]},"appCode":"x"}"#;
        assert_eq!(
            without_wrapper(full.as_bytes(), 0).unwrap(),
            r#"{"appCode":"x","metadata":{}}"#,
        );
    }

    #[test]
    fn without_wrapper_rejects_missing_wrapper() {
        // Index out of range.
        let full = r#"{"metadata":{"wrappers":[{"address":"0x00000000000000000000000000000000000000aa","data":"0x"}]}}"#;
        assert!(without_wrapper(full.as_bytes(), 1).is_none());
        // No wrappers, no metadata, wrong shapes, not JSON.
        assert!(without_wrapper(br#"{"metadata":{}}"#, 0).is_none());
        assert!(without_wrapper(br#"{}"#, 0).is_none());
        assert!(without_wrapper(br#"{"metadata":[]}"#, 0).is_none());
        assert!(without_wrapper(br#"{"metadata":{"wrappers":{}}}"#, 0).is_none());
        assert!(without_wrapper(b"not json", 0).is_none());
    }

    #[test]
    fn wrapper_cache_detects_wrappers() {
        let cache = WrapperCache::new(100);
        let h = |b: u8| AppDataHash([b; 32]);

        assert!(!cache.has_wrappers(&h(1), None));
        assert!(!cache.has_wrappers(&h(2), Some("{}")));
        assert!(!cache.has_wrappers(&h(3), Some(r#"{"metadata": {}}"#)));
        assert!(!cache.has_wrappers(&h(4), Some(r#"{"metadata": {"wrappers": []}}"#)));
        assert!(cache.has_wrappers(
            &h(5),
            Some(r#"{"metadata": {"wrappers": [{"address": "0x0000000000000000000000000000000000000001", "data": "0x"}]}}"#),
        ));

        // Second call hits the cache
        assert!(cache.has_wrappers(&h(5), None));
    }

    #[test]
    fn misc() {
        let mut validator = Validator::default();

        let not_json = "hello world".as_bytes();
        let err = validator.validate(not_json).unwrap_err();
        dbg!(err);

        let not_object = "[]".as_bytes();
        let err = validator.validate(not_object).unwrap_err();
        dbg!(err);

        let object = "{}".as_bytes();
        let validated = validator.validate(object).unwrap();
        dbg!(validated.hash);

        let ok_no_metadata = r#"{"hello":"world"}"#.as_bytes();
        validator.validate(ok_no_metadata).unwrap();

        let bad_metadata = r#"{"hello":"world","metadata":[1]}"#.as_bytes();
        let err = validator.validate(bad_metadata).unwrap_err();
        dbg!(err);

        let ok_metadata = r#"{"hello":"world","metadata":{}}"#.as_bytes();
        validator.validate(ok_metadata).unwrap();

        validator.size_limit = 1;
        let size_limit = r#"{"hello":"world"}"#.as_bytes();
        let err = validator.validate(size_limit).unwrap_err();
        dbg!(err);
    }

    #[test]
    fn validate_rejects_fast_path_with_valid_from() {
        let validator = Validator::default();

        validator
            .validate(r#"{ "metadata": { "enableFastPath": true } }"#.as_bytes())
            .unwrap();
        validator
            .validate(r#"{ "metadata": { "validFrom": 1700000000 } }"#.as_bytes())
            .unwrap();

        let err = validator
            .validate(
                r#"{ "metadata": { "enableFastPath": true, "validFrom": 1700000000 } }"#.as_bytes(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"));
    }

    #[test]
    fn validate_rejects_wait_for_cow_with_other_execution_modes() {
        let validator = Validator::default();

        validator
            .validate(r#"{ "metadata": { "enableWaitForCow": true } }"#.as_bytes())
            .unwrap();

        for conflicting in [
            r#"{ "metadata": { "enableWaitForCow": true, "enableFastPath": true } }"#,
            r#"{ "metadata": { "enableWaitForCow": true, "validFrom": 1700000000 } }"#,
            r#"{ "metadata": { "enableWaitForCow": true, "enableFastPath": true, "validFrom": 1700000000 } }"#,
        ] {
            let err = validator.validate(conflicting.as_bytes()).unwrap_err();
            assert!(
                err.to_string().contains("mutually exclusive"),
                "{conflicting}: {err}",
            );
        }
    }

    #[test]
    fn missing_document_does_not_poison_the_cache() {
        let cache = WrapperCache::new(100);
        let h = AppDataHash([1; 32]);
        let doc = r#"{"metadata": {"wrappers": [{"address": "0x0000000000000000000000000000000000000001", "data": "0x"}]}}"#;
        assert!(!cache.has_wrappers(&h, None));
        assert!(
            cache.has_wrappers(&h, Some(doc)),
            "cache returned false for a document that has wrappers"
        );
    }
}
