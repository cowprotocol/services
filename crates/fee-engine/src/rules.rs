//! Rule definitions and their compilation into a [`RuleSet`].

use {
    crate::{
        AppData,
        Evaluator,
        Fee,
        FeeFactor,
        NativePrices,
        OrderView,
        PartnerFee,
        evaluator::{RuleError, Skipped},
        fee,
        order_view,
    },
    alloy_primitives::U256,
    cel::{
        Context,
        Env,
        Program,
        common::{
            types::{CelBool, CelMap, CelMapKey},
            value::Val,
        },
    },
    chain::Chain,
    chrono::{DateTime, Utc},
    model::order::{EthflowData, OnchainOrderData, Order, OrderData, OrderMetadata},
    rust_decimal::{Decimal, prelude::FromPrimitive},
    serde::{Deserialize, Deserializer, de},
    std::{
        collections::{BTreeMap, HashMap, HashSet},
        fmt,
        sync::Arc,
    },
};

/// A rule as written: a name, two CEL expressions and the chains it is for.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleDefinition {
    #[serde(deserialize_with = "non_empty")]
    pub name: String,
    #[serde(deserialize_with = "non_empty")]
    pub when: String,
    #[serde(deserialize_with = "non_empty")]
    pub fee: String,
    /// The chains the rule applies on, e.g. `["mainnet", "bnb"]`. A host on
    /// another chain drops the rule. Empty applies the rule on every chain.
    #[serde(
        default,
        rename = "specific-to",
        deserialize_with = "parse_chain_names"
    )]
    pub specific_to: Vec<Chain>,
}

impl RuleDefinition {
    /// Whether the rule applies on `chain`: `specific-to` is empty or names it.
    pub fn applies_on(&self, chain: Chain) -> bool {
        self.specific_to.is_empty() || self.specific_to.contains(&chain)
    }
}

/// At least one chain, each by its [`Chain::as_str`] name. An absent list is
/// empty through `#[serde(default)]`, but a file may not write an empty one.
fn parse_chain_names<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Chain>, D::Error> {
    let names = Vec::<String>::deserialize(deserializer)?;
    if names.is_empty() {
        return Err(de::Error::invalid_length(0, &"at least one chain"));
    }
    names
        .iter()
        .map(|name| {
            name.parse()
                .map_err(|_| de::Error::custom(format!("chain name `{name}` not supported")))
        })
        .collect()
}

/// A string with more than whitespace in it.
fn non_empty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.trim().is_empty() {
        return Err(de::Error::invalid_value(
            de::Unexpected::Str(&value),
            &"a non-empty string",
        ));
    }
    Ok(value)
}

/// A rule set as written: named lists, the rules in the order they are
/// tried and the cap on partner fees.
///
/// ```toml
/// [partner-fees]
/// max-volume-bps = 100
///
/// [lists]
/// stablecoins = ["0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"]
///
/// [[rule]]
/// name = "Stable swaps"
/// when = "order.sellToken in stablecoins && order.buyToken in stablecoins"
/// fee = "volume(0.3)"
/// ```
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RuleSetDefinition {
    #[serde(default)]
    pub lists: BTreeMap<String, Vec<String>>,
    #[serde(default, rename = "rule")]
    pub rules: Vec<RuleDefinition>,
    /// Without the table the engine returns no partner fee.
    pub partner_fees: Option<PartnerFees>,
}

impl RuleSetDefinition {
    /// The definition for `chain`, and the rules whose `specific-to` does not
    /// name `chain`. The definition leaves those rules out.
    pub fn new(
        lists: BTreeMap<String, Vec<String>>,
        rules: Vec<RuleDefinition>,
        partner_fees: Option<PartnerFees>,
        chain: Chain,
    ) -> (Self, Vec<RuleDefinition>) {
        let (rules, dropped) = rules.into_iter().partition(|rule| rule.applies_on(chain));
        let definition = Self {
            lists,
            rules,
            partner_fees,
        };
        (definition, dropped)
    }
}

/// How the engine caps an order's partner fees.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartnerFees {
    /// Basis points of the volume all partner fees may take together.
    #[serde(rename = "max-volume-bps", deserialize_with = "bps_of_volume")]
    pub max_volume: FeeFactor,
}

/// Basis points of the volume as a fee factor. Finer than 0.01 bps is refused,
/// not rounded, as for a `volume` argument.
fn bps_of_volume<'de, D: Deserializer<'de>>(deserializer: D) -> Result<FeeFactor, D::Error> {
    let bps = f64::deserialize(deserializer)?;
    Decimal::from_f64(bps)
        .ok_or(fee::FactorError::OutOfRange)
        .and_then(|number| fee::factor_on_grid(number, fee::BPS))
        .map_err(|error| de::Error::custom(format!("max-volume-bps = {bps} {error}")))
}

/// Names the evaluator binds itself; a list under one of them would be
/// shadowed or overwritten without any error.
const RESERVED_NAMES: [&str; 3] = ["order", "now", "math"];

/// Why a set of rule definitions was refused.
#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error("rule number {number} has an empty name")]
    EmptyRuleName { number: usize },
    #[error("rule `{name}` is defined twice")]
    DuplicateRule { name: String },
    #[error("list `{name}` takes a name the engine binds itself")]
    ReservedList { name: String },
    #[error("rule `{rule}`: `{field}` does not compile: {message}")]
    Expression {
        rule: String,
        field: Field,
        message: String,
    },
}

/// One expression that gave no usable value on a sample order.
#[derive(Debug, thiserror::Error)]
#[error("rule `{rule}`: `{field}` {error} on {sample}")]
pub struct SampleOrderError {
    pub rule: String,
    pub field: Field,
    pub error: RuleError,
    pub sample: Sample,
}

/// The sample order an expression failed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sample {
    /// Every optional field present, every timestamp `now`, amounts, `volume`
    /// and `volatilityBps` 1. It runs once for each partner fee kind.
    Full,
    /// No optional field present; otherwise the same.
    Bare,
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Sample::Full => "a sample order",
            Sample::Bare => "a sample order with no optional field",
        })
    }
}

/// The two expressions of a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    When,
    Fee,
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Field::When => "when",
            Field::Fee => "fee",
        })
    }
}

/// One compiled rule.
pub struct Rule {
    name: String,
    pub(crate) when: Program,
    pub(crate) fee: Program,
    /// The fees of a `fee` that names no variable, e.g. `volume(2)`: the same
    /// for every order, so evaluated once.
    pub(crate) constant_fees: Option<Vec<Fee>>,
}

impl fmt::Debug for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rule")
            .field("name", &self.name)
            .field("when", &self.when())
            .field("fee", &self.fee())
            .finish()
    }
}

impl Rule {
    /// Compiles both expressions of a definition.
    fn compile(
        env: &Env,
        RuleDefinition {
            name, when, fee, ..
        }: RuleDefinition,
    ) -> Result<Self, CompileError> {
        let compile = |field, source: &str| {
            env.compile(source).map_err(|err| CompileError::Expression {
                rule: name.clone(),
                field,
                message: err.to_string(),
            })
        };
        let when = compile(Field::When, &when)?;
        let fee = compile(Field::Fee, &fee)?;
        Ok(Self {
            name,
            when,
            fee,
            constant_fees: None,
        })
    }

    /// Evaluates the `fee` now if it names no variable. One that fails stays
    /// unevaluated, so that it is reported like any other.
    fn evaluate_constant_fee(&mut self, context: &Context) {
        if self.fee.references().variables().is_empty() {
            self.constant_fees = self
                .fee
                .execute(context)
                .ok()
                .and_then(|value| fee::fees_from_value(&value).ok());
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The condition as written.
    pub fn when(&self) -> &str {
        &self.when.source_info().source
    }

    /// The fee expression as written.
    pub fn fee(&self) -> &str {
        &self.fee.source_info().source
    }
}

/// A checked, immutable set of rules.
pub struct RuleSet {
    rules: Vec<Rule>,
    /// The fee functions and the lists, bound once for every evaluation.
    pub(crate) context: Context<'static, 'static>,
    max_partner_fee: Option<FeeFactor>,
}

impl fmt::Debug for RuleSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuleSet")
            .field("rules", &self.rules)
            .field("max_partner_fee", &self.max_partner_fee)
            .finish_non_exhaustive()
    }
}

impl RuleSet {
    /// Compiles the rules in the order they are tried, with the CEL stdlib and
    /// its math and strings extensions. Each list becomes a CEL list. Any
    /// failure refuses the whole set.
    pub fn new(
        RuleSetDefinition {
            lists,
            rules: definitions,
            partner_fees,
        }: RuleSetDefinition,
    ) -> Result<Self, CompileError> {
        let mut env = Env::stdlib();
        cel::extensions::math(&mut env).expect("math names are free in the stdlib");
        cel::extensions::strings(&mut env).expect("strings names are free in the stdlib");
        let env = Arc::new(env);
        let mut rules = Vec::with_capacity(definitions.len());
        if let Some(name) = lists
            .keys()
            .find(|name| RESERVED_NAMES.contains(&name.as_str()))
        {
            return Err(CompileError::ReservedList { name: name.clone() });
        }
        let mut names = HashSet::new();
        for (index, definition) in definitions.into_iter().enumerate() {
            if definition.name.trim().is_empty() {
                return Err(CompileError::EmptyRuleName { number: index + 1 });
            }
            if !names.insert(definition.name.trim().to_owned()) {
                return Err(CompileError::DuplicateRule {
                    name: definition.name,
                });
            }
            rules.push(Rule::compile(&env, definition)?);
        }
        let mut context = Context::with_env(env);
        fee::register_fee_functions(&mut context);
        for (name, list) in list_values(&lists) {
            context.add_variable_as_val(name, list);
        }
        for rule in &mut rules {
            rule.evaluate_constant_fee(&context);
        }
        Ok(Self {
            rules,
            context,
            max_partner_fee: partner_fees.map(|fees| fees.max_volume),
        })
    }

    /// Runs every rule against two sample orders and reports each expression
    /// that yields no bool or no fee: every expression on the full sample,
    /// then the rules a real order would skip on the bare one. See the README.
    pub fn validate_on_sample_order(&self) -> Result<(), Vec<SampleOrderError>> {
        let now = Utc::now();
        let evaluator = self.evaluator(now);
        let error = |sample| {
            move |skipped: Skipped<'_>| SampleOrderError {
                rule: skipped.rule.name().to_owned(),
                field: skipped.field,
                error: skipped.error,
                sample,
            }
        };
        let mut errors: Vec<SampleOrderError> = Vec::new();
        let mut report = |skipped: Vec<Skipped<'_>>, sample| {
            for skipped in skipped {
                let found = errors
                    .iter()
                    .any(|found| found.rule == skipped.rule.name() && found.field == skipped.field);
                if !found {
                    errors.push(error(sample)(skipped));
                }
            }
        };
        // The full sample runs once for each partner fee, with that fee alone.
        // Thus `exists` or `all` cannot stop before the keys of a later fee.
        let app_data = sample_app_data();
        let order = full_sample_order(now);
        for fee in &app_data.partner_fees {
            let app_data = AppData {
                partner_fees: vec![*fee],
                ..app_data.clone()
            };
            report(
                evaluator.evaluate_all_expressions(OrderView {
                    order: &order,
                    app_data: &app_data,
                    partner_fees: &[],
                    in_market: false,
                    canonical_batches: true,
                    native_prices: sample_native_prices(),
                    volatility_bps: Some(1.),
                }),
                Sample::Full,
            );
        }
        let mut bare = evaluator.evaluate(OrderView {
            order: &bare_sample_order(now),
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
            volatility_bps: None,
        });
        // Every rule runs, also the rules after a match.
        bare.by_ref().for_each(drop);
        report(std::mem::take(&mut bare.skipped), Sample::Bare);
        if errors.is_empty() {
            return Ok(());
        }
        Err(errors)
    }

    /// The rules in the order they are tried.
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// The cap on an order's partner fees together, as a share of the volume.
    /// `None` counts no partner fee.
    pub fn max_partner_fee(&self) -> Option<FeeFactor> {
        self.max_partner_fee
    }

    /// Evaluates orders at `now`. Cheap: lists and functions are bound
    /// once, in [`RuleSet::new`].
    pub fn evaluator(&self, now: DateTime<Utc>) -> Evaluator<'_> {
        Evaluator::new(self, now)
    }
}

/// An order with no optional field present and every timestamp `now`, so
/// that time arithmetic does not underflow. Amounts are 1, so a ratio of two
/// is defined; `feeAmount` stays 0, as the API refuses any other.
pub(crate) fn bare_sample_order(now: DateTime<Utc>) -> Order {
    Order {
        data: OrderData {
            sell_amount: U256::ONE,
            buy_amount: U256::ONE,
            valid_to: now.timestamp() as u32,
            ..Default::default()
        },
        metadata: OrderMetadata {
            creation_date: now,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The bare sample with every optional field present, so that a rule can
/// reach any name the view may hold.
pub(crate) fn full_sample_order(now: DateTime<Utc>) -> Order {
    let mut order = bare_sample_order(now);
    order.metadata = OrderMetadata {
        ethflow_data: Some(EthflowData {
            user_valid_to: now.timestamp(),
            ..Default::default()
        }),
        onchain_order_data: Some(OnchainOrderData::default()),
        onchain_user: Some(Default::default()),
        valid_from: Some(now.timestamp() as u32),
        fast_path: true,
        wait_for_cow: true,
        ..order.metadata
    };
    order
}

/// Every native price set to 1, for the full sample order.
pub(crate) fn sample_native_prices() -> NativePrices {
    NativePrices {
        sell_token: Some(1.),
        buy_token: Some(1.),
        usd: Some(1.),
    }
}

/// App data with every field set, for the full sample order.
pub(crate) fn sample_app_data() -> AppData {
    AppData {
        app_code: Some("sample".to_owned()),
        flashloan: true,
        partner_fees: vec![
            PartnerFee::Volume { bps: 0 },
            PartnerFee::Surplus {
                bps: 0,
                max_volume_bps: 0,
            },
            PartnerFee::PriceImprovement {
                bps: 0,
                max_volume_bps: 0,
            },
        ],
    }
}

/// Each list as a CEL map of its members to `true`, hex members lowercased
/// like the order view's. `in`, e.g. `order.sellToken in stablecoins`, is
/// then a key lookup; it would scan a CEL list.
fn list_values(lists: &BTreeMap<String, Vec<String>>) -> Vec<(String, Box<dyn Val>)> {
    lists
        .iter()
        .map(|(name, members)| {
            let members: HashMap<_, _> = members
                .iter()
                .map(|member| {
                    let present: Box<dyn Val> = Box::new(CelBool::from(true));
                    (CelMapKey::from(order_view::normalize(member)), present)
                })
                .collect();
            let members: Box<dyn Val> = Box::new(CelMap::from(members));
            (name.clone(), members)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, when: &str, fee: &str) -> RuleDefinition {
        RuleDefinition {
            name: name.to_owned(),
            when: when.to_owned(),
            fee: fee.to_owned(),
            specific_to: Vec::new(),
        }
    }

    #[test]
    fn keeps_rule_order_and_sources() {
        let rules = RuleSet::new(RuleSetDefinition {
            rules: vec![
                rule("First", "order.kind == 'sell'", "volume(1)"),
                rule("Second", "true", "no_fee()"),
            ],
            ..Default::default()
        })
        .unwrap();
        let names: Vec<_> = rules.rules().iter().map(Rule::name).collect();
        assert_eq!(names, ["First", "Second"]);
        assert_eq!(rules.rules()[0].when(), "order.kind == 'sell'");
        assert_eq!(rules.rules()[1].fee(), "no_fee()");
    }

    #[test]
    fn rule_set_is_shared_across_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<RuleSet>();
    }

    #[test]
    fn lowercases_hex_list_members() {
        let lists = BTreeMap::from([(
            "tokens".to_owned(),
            vec!["0xAbC".to_owned(), "Acme".to_owned()],
        )]);
        let rules = RuleSet::new(RuleSetDefinition {
            lists,
            rules: vec![rule(
                "Lowercase",
                "'0xabc' in tokens && 'Acme' in tokens && size(tokens) == 2",
                "no_fee()",
            )],
            ..Default::default()
        })
        .unwrap();
        let mut evaluation = rules.evaluator(Utc::now()).evaluate(OrderView {
            order: &Order::default(),
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
            volatility_bps: None,
        });
        assert!(evaluation.next().is_some());
    }

    #[test]
    fn evaluates_once_only_a_fee_that_names_no_variable() {
        let rules = RuleSet::new(RuleSetDefinition {
            rules: vec![
                rule("constant", "true", "[surplus(50, 98), volume(2)]"),
                rule("reads the order", "true", "volume(order.inMarket ? 1 : 2)"),
                rule("reads the time", "true", "volume(now > now ? 1 : 2)"),
                rule("fails", "true", "volume(-1)"),
            ],
            ..Default::default()
        })
        .unwrap();
        let constant: Vec<_> = rules
            .rules()
            .iter()
            .map(|rule| rule.constant_fees.clone())
            .collect();
        let fees = vec![
            Fee::Surplus {
                factor: FeeFactor::try_from(0.5).unwrap(),
                max_volume_factor: FeeFactor::try_from(0.0098).unwrap(),
            },
            Fee::Volume {
                factor: FeeFactor::try_from(0.0002).unwrap(),
            },
        ];
        assert_eq!(constant, [Some(fees.clone()), None, None, None]);

        let mut evaluation = rules.evaluator(Utc::now()).evaluate(OrderView {
            order: &Order::default(),
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
            volatility_bps: None,
        });
        let matches: Vec<_> = evaluation.by_ref().collect();
        assert_eq!(matches[0].fees, fees);
        assert_eq!(evaluation.skipped.len(), 1);
        assert_eq!(evaluation.skipped[0].rule.name(), "fails");
    }

    #[test]
    fn refuses_bad_definitions() {
        let error = |rules| {
            RuleSet::new(RuleSetDefinition {
                rules,
                ..Default::default()
            })
            .unwrap_err()
        };

        assert!(matches!(
            error(vec![rule("x", "order.sellToken in", "volume(1)")]),
            CompileError::Expression {
                field: Field::When,
                ..
            }
        ));
        assert!(matches!(
            error(vec![rule("x", "true", "volume(")]),
            CompileError::Expression {
                field: Field::Fee,
                ..
            }
        ));
        assert!(matches!(
            error(vec![
                rule("x", "true", "volume(1)"),
                rule("x", "true", "volume(1)")
            ]),
            CompileError::DuplicateRule { .. }
        ));
        assert!(matches!(
            error(vec![rule("x", "true", "volume(1)"), rule("x ", "true", "volume(1)")]),
            CompileError::DuplicateRule { ref name } if name == "x "
        ));
        for name in ["", " "] {
            assert!(matches!(
                error(vec![
                    rule("x", "true", "volume(1)"),
                    rule(name, "true", "volume(1)")
                ]),
                CompileError::EmptyRuleName { number: 2 }
            ));
        }
    }

    #[test]
    fn refuses_reserved_list_names() {
        for name in RESERVED_NAMES {
            let lists = BTreeMap::from([(name.to_owned(), vec![])]);
            assert!(matches!(
                RuleSet::new(RuleSetDefinition {
                    lists,
                    ..Default::default()
                })
                .unwrap_err(),
                CompileError::ReservedList { name: found } if found == name
            ));
        }
    }

    fn validate(rules: Vec<RuleDefinition>) -> Result<(), Vec<SampleOrderError>> {
        RuleSet::new(RuleSetDefinition {
            rules,
            ..Default::default()
        })
        .unwrap()
        .validate_on_sample_order()
    }

    #[test]
    fn validates_every_expression_on_a_sample_order() {
        validate(vec![
            rule(
                "Ethflow",
                "order.?ethflowData.userValidTo.orValue(0u) > 0u",
                "no_fee()",
            ),
            rule("Fast path", "order.fastPath", "no_fee()"),
            rule(
                "App code",
                "order.appData.?appCode.orValue('') == 'sample'",
                "no_fee()",
            ),
            rule(
                "Ratio",
                "order.?ethflowData.optMap(e, e.userValidTo + 1u).orValue(0u) > 0u",
                "volume(math.least(10.0, order.buyAmount / order.sellAmount))",
            ),
            rule(
                "Expiry",
                "order.validTo - 3600u > 0u && now - timestamp(int(order.validTo)) < \
                 duration('1h')",
                "no_fee()",
            ),
            rule(
                "Valid from",
                "order.?validFrom.orValue(0u) + 1u > 0u",
                "no_fee()",
            ),
            rule("Default", "true", "[surplus(50, 100), volume(0.3)]"),
        ])
        .unwrap();

        let errors = |definitions| validate(definitions).unwrap_err();
        assert!(matches!(
            errors(vec![rule("Not a bool", "order.sellAmount", "volume(1)")])[..],
            [SampleOrderError {
                ref rule,
                field: Field::When,
                error: RuleError::NotABool(_),
                sample: Sample::Full,
            }] if rule == "Not a bool"
        ));
        assert!(matches!(
            errors(vec![rule("Misspelt", "order.sellAmout > 0", "volume(1)")])[..],
            [SampleOrderError {
                field: Field::When,
                error: RuleError::Execution(_),
                ..
            }]
        ));
        assert!(matches!(
            errors(vec![rule("Never matches", "false", "volume(0.001)")])[..],
            [SampleOrderError {
                field: Field::Fee,
                error: RuleError::NotAFee(_),
                ..
            }]
        ));
        assert_eq!(
            errors(vec![rule("x", "true", "volume('ten')")])[0].to_string(),
            "rule `x`: `fee` `volume` argument `bps` is string instead of a number on a sample \
             order"
        );
    }

    #[test]
    fn reports_fields_a_real_order_may_lack() {
        validate(vec![
            rule(
                "Guarded",
                "order.?ethflowData.userValidTo.orValue(0u) != 0u",
                "volume(1)",
            ),
            rule(
                "Fee behind its guard",
                "order.?validFrom.hasValue()",
                "volume(order.validFrom > 0u ? 1 : 2)",
            ),
            rule(
                "Nested",
                "order.?ethflowData.userValidTo.hasValue()",
                "no_fee()",
            ),
            rule(
                "Size",
                "order.?volume.hasValue() && order.volume >= 100000.0",
                "volume(1)",
            ),
            rule(
                "Volatile",
                "order.?volatilityBps.hasValue() && order.volatilityBps >= 50.0",
                "volume(1)",
            ),
            rule(
                "Partner volume fee",
                "order.appData.metadata.partnerFee.exists(fee, has(fee.volumeBps) && \
                 fee.volumeBps > 0u)",
                "volume(1)",
            ),
        ])
        .unwrap();

        let errors = validate(vec![
            rule(
                "Unguarded",
                "order.ethflowData.userValidTo != 0u",
                "volume(1)",
            ),
            rule(
                "Last field only",
                "has(order.ethflowData.userValidTo)",
                "no_fee()",
            ),
            rule("Misspelt", "order.sellAmout > 0", "volume(1)"),
            rule("App code", "order.appData.appCode == 'sample'", "no_fee()"),
            rule("Unguarded volume", "order.volume > 0.0", "no_fee()"),
            rule(
                "Unguarded volatility",
                "order.volatilityBps > 0.0",
                "no_fee()",
            ),
            rule(
                "Unguarded partner fee",
                "order.appData.metadata.partnerFee.exists(fee, fee.volumeBps > 0u)",
                "no_fee()",
            ),
            rule(
                "Unguarded partner fee, true at 0",
                "order.appData.metadata.partnerFee.exists(fee, fee.volumeBps < 10u)",
                "no_fee()",
            ),
        ])
        .unwrap_err();
        let reported: Vec<_> = errors
            .iter()
            .map(|error| (error.rule.as_str(), error.field, error.sample))
            .collect();
        assert_eq!(
            reported,
            [
                ("Misspelt", Field::When, Sample::Full),
                // The full sample runs once for each partner fee kind.
                ("Unguarded partner fee", Field::When, Sample::Full),
                (
                    "Unguarded partner fee, true at 0",
                    Field::When,
                    Sample::Full
                ),
                ("Unguarded", Field::When, Sample::Bare),
                ("Last field only", Field::When, Sample::Bare),
                ("App code", Field::When, Sample::Bare),
                ("Unguarded volume", Field::When, Sample::Bare),
                ("Unguarded volatility", Field::When, Sample::Bare),
            ]
        );
        assert!(errors.iter().all(|error| matches!(
            error.error,
            RuleError::Execution(cel::ExecutionError::NoSuchKey(_))
        )));
        let message = errors[3].to_string();
        assert!(message.contains("No such key: ethflowData"), "{message}");
        assert!(message.ends_with("on a sample order with no optional field"));
    }

    #[test]
    fn drops_the_rules_specific_to_other_chains() {
        let for_chains = |name: &str, chains: &[Chain]| RuleDefinition {
            specific_to: chains.to_vec(),
            ..rule(name, "true", "volume(1)")
        };
        let split = |chain| {
            let rules = vec![
                for_chains("Mainnet and BNB", &[Chain::Mainnet, Chain::Bnb]),
                for_chains("Base", &[Chain::Base]),
                for_chains("Everywhere", &[]),
            ];
            let (definition, dropped) =
                RuleSetDefinition::new(Default::default(), rules, None, chain);
            let names = |rules: Vec<RuleDefinition>| -> Vec<String> {
                rules.into_iter().map(|rule| rule.name).collect()
            };
            (names(definition.rules), names(dropped))
        };
        assert_eq!(
            split(Chain::Bnb),
            (
                vec!["Mainnet and BNB".to_owned(), "Everywhere".to_owned()],
                vec!["Base".to_owned()]
            )
        );
        assert_eq!(
            split(Chain::Base),
            (
                vec!["Base".to_owned(), "Everywhere".to_owned()],
                vec!["Mainnet and BNB".to_owned()]
            )
        );
        assert_eq!(
            split(Chain::Gnosis),
            (
                vec!["Everywhere".to_owned()],
                vec!["Mainnet and BNB".to_owned(), "Base".to_owned()]
            )
        );
    }

    #[test]
    fn specific_to_is_empty_only_when_absent() {
        let parse = |extra: &str| {
            toml::from_str::<RuleDefinition>(&format!(
                "name = 'x'\nwhen = 'true'\nfee = 'volume(1)'\n{extra}"
            ))
        };
        assert!(parse("").unwrap().specific_to.is_empty());
        assert_eq!(
            parse("specific-to = ['bnb', 'arbitrum-one']")
                .unwrap()
                .specific_to,
            [Chain::Bnb, Chain::ArbitrumOne]
        );
        assert!(parse("specific-to = []").is_err());
        let error = parse("specific-to = ['xdai']").unwrap_err().to_string();
        assert!(error.contains("chain name `xdai` not supported"), "{error}");
        assert!(parse("specific-to = ['1']").is_err());
        assert!(parse("specific-to = [1]").is_err());
    }

    #[test]
    fn sample_order_validation_reports_every_failure() {
        let rules = RuleSet::new(RuleSetDefinition {
            rules: vec![
                rule("Both", "order.sellAmount", "volume(0.001)"),
                rule("Fine", "true", "volume(1)"),
                rule("Fee", "true", "volume('ten')"),
            ],
            ..Default::default()
        })
        .unwrap();
        let failed: Vec<_> = rules
            .validate_on_sample_order()
            .unwrap_err()
            .iter()
            .map(|error| (error.rule.clone(), error.field))
            .collect();
        assert_eq!(
            failed,
            [
                ("Both".to_owned(), Field::When),
                ("Both".to_owned(), Field::Fee),
                ("Fee".to_owned(), Field::Fee),
            ]
        );
    }
}
