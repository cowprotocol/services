# fee-engine

Rule-based protocol fees. A `RuleSet` holds named lists and an ordered list
of rules. For every order the engine gives an iterator over the rules whose
`when` is true, in rule order, with their fees. It runs a rule only when the
caller asks for the next match, so a caller that needs only the first match
runs no rule after it. The partner fees of the order's app data are not
rules: the engine returns them apart, capped, to charge with the picked fees.

## Rules

A rule is a `RuleDefinition`: a name and two [CEL](https://cel.dev)
expressions. `when` must return a bool. `fee` must return one fee or a list
of fees. `RuleSet::new` refuses the whole set when a rule name is empty or
repeats, a list takes a reserved name or an expression does not compile. A
rule whose expression fails at run time is skipped and reported to the
caller.

`RuleSet::validate_on_sample_order` is a separate pass over two sample
orders, so one run shows all the mistakes. On the full sample (every
optional field present, run once for each partner fee kind with that fee
alone) both expressions of every rule run, whatever `when` says, and every
`when` that does not return a bool and every `fee` that does not return
valid fees is reported. This catches a misspelt name or a bad fee
argument such as `volume(0.001)` at load time instead of on the first order.
On the bare sample (no optional field present) the rules run as on a real
order, up to the last rule (not only to the first match), and every rule that
is skipped is reported. This catches a rule that
reads a field an order may lack, such as `order.ethflowData.userValidTo`,
directly instead of through the optional operator
(`order.?ethflowData.userValidTo`), which would be skipped on every order
that is not an ethflow order.

The pass has limits:

- A ternary, `&&` or `||` runs only what the sample order reaches. The
  sample is out of market, so the bad argument in `order.inMarket ?
  volume(0.001) : volume(1)` is not found; a static check of every branch is
  planned.
- Every amount in the samples is 1, and every timestamp is `now`. A fee
  computed from the order is checked only at those values:
  `volume(order.buyAmount / order.sellAmount)` passes, but on a real order
  it can give an out-of-range argument, and the rule is then skipped and
  reported.

```
name: Stablecoin swaps
when: order.sellToken in stablecoins && order.buyToken in stablecoins
fee:  volume(10)

name: Default
when: true
fee:  surplus(50, 100)
```

## The rules file

`load_rules_from_str(source)` reads a `RuleSetDefinition` from TOML:
`[lists]` holds named lists of strings, each `[[rule]]` table is a rule,
tried in file order, and `[partner-fees]` holds `max-volume-bps`, the basis
points of the volume an order's partner fees may take together; it lands on
the fee grid like a fee argument. Without the table the engine returns no
partner fee.
Unknown top-level and rule keys are refused; any key under `[lists]` is a
list name, so a list that no rule names loads without error. The file goes
through `RuleSet::new` and `RuleSet::validate_on_sample_order`; any failure
refuses the whole file as a `LoadError`: `Toml` (does not parse, unknown
key, missing field, a rule field that is empty or a bad `max-volume-bps`;
names the line and column), `Rules` (a `CompileError`) or `SampleOrder` (every
`SampleOrderError`). A file without rules loads: no order pays a protocol
fee.

A rule can have `specific-to`, a list of chain names, each as
`chain::Chain::as_str` gives it: `mainnet`, `gnosis`, `sepolia`,
`arbitrum-one`, `base`, `bnb`, `avalanche`, `optimism`, `polygon`,
`plasma`, `ink`, `robinhood` or `hardhat` (local tests). Gnosis Chain is
`gnosis`, not `xdai`. Any other name, or an empty list, is refused:
`load_rules_from_str` gives a `Toml` error, and `load_rules_toml` gives a
`MalformedRule` error. A rule without `specific-to` applies on every chain.
The host gives its `Chain` to `load_rules_toml`; `RulesToml::into_definition`
passes it to `RuleSetDefinition::new`, which leaves out each rule for other
chains. Such a rule is not compiled or checked. `load_rules_toml` gives these
rules back to the host, which can log them. `load_rules_from_str` keeps every
rule.

`load_rules_toml(RulesToml { lists, rules, partner_fees }, chain)` loads the same
tables as raw `toml::Value`s, e.g. from a section of a host config, so the
host need not know their shape. `None` is an absent table, as in a file. It
refuses them as `load_rules_from_str` does, but without a line or column: a
malformed rule is a `MalformedRule` error that names the rule by its number,
and any other malformed value is a `Toml` error.

```toml
[partner-fees]
max-volume-bps = 100

[lists]
stablecoins = [
  "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", # USDC
  "0xdAC17F958D2ee523a2206206994597C13D831ec7", # USDT
]
jit_makers = ["0x1111111111111111111111111111111111111111"]

[[rule]]
name = "JIT makers"
when = 'order.owner in jit_makers'
fee  = 'no_fee()'

[[rule]]
name = "Trust Wallet"
when = 'order.appData.?appCode.orValue("").lowerAscii() == "trust wallet"'
fee  = 'no_fee()'

[[rule]]
name = "Stablecoin swaps"
when = 'order.sellToken in stablecoins && order.buyToken in stablecoins'
fee  = 'volume(10)'

[[rule]]
name = "Mainnet and BNB"
when = 'order.kind == "sell"'
fee  = 'volume(2)'
specific-to = ["mainnet", "bnb"]

[[rule]]
name = "Default"
when = 'true'
fee  = 'surplus(50, 100)'
```

`tests/mainnet.toml` is the mainnet policy as rules, with short token
lists. A fee decision is identified by `Match::rule.name()`. To resolve that
name to the rule text in git, the host must log which rules file it loaded.

## Names bound once

`RuleSet::new` binds the names in this section once, except `now`. Each
order is then evaluated in a child scope on top of them, which adds `now` and
the names of the next section.

### The CEL standard library

The operators (`==`, `&&`, `||`, `in`, `? :`, arithmetic), the standard
functions (`size`, `startsWith`, `endsWith`, `contains`, `matches`,
`timestamp`, `duration`, `string`, `int`) and the macros (`has`, `exists`,
`all`, `filter`, `map`). Optional values are on: `a.?b` reaches a field an
order may lack without failing; see the `order` section.

```
when: order.kind == "sell" && order.sellAmount > 1e21
fee:  surplus(order.partiallyFillable ? 40 : 50, 100)
```

### Fee functions

The only values a `fee` expression may return. Arguments are CEL expressions,
so a fee can depend on the order. A list stacks several fees. Every argument
must land on a grid of 1e-6 of the volume (two decimal places for `bps`,
four for a percent); a finer value is rejected, not rounded.

A `fee` that names no variable, such as `[surplus(50, 98), volume(2)]`, is
evaluated once when the rules load, not for each order. Where the evaluation
cost matters, put the condition in `when` and keep the `fee` constant.

- `volume(bps)` — `bps / 10000` of the volume.
- `surplus(share, max_volume_bps)` — `share` percent of the surplus over the
  limit price, at most `max_volume_bps / 10000` of the volume.
- `price_improvement(share, max_volume_bps)` — `share` percent of the
  improvement over the quote after volume fees, with the same cap.
- `no_fee()` — no protocol fee.

```
fee: [volume(order.kind == "sell" ? 2 : 5), price_improvement(30, 50)]
fee: no_fee()
```

### The CEL math extension

`math.greatest`, `math.least`, `math.ceil`, `math.floor`, `math.round`,
`math.abs`, `math.sqrt` and the rest of the
[math extension](https://github.com/google/cel-spec/blob/master/doc/extensions/math.md).
`greatest` and `least` bound a computed fee inside the rule.

```
fee: volume(math.greatest(1.0, math.least(10.0, order.sellAmount / 1e20)))
```

### The CEL strings extension

`lowerAscii`, `upperAscii`, `split`, `join`, `substring`, `trim`, `replace`,
`format` and the rest of the
[strings extension](https://github.com/google/cel-spec/blob/master/doc/extensions/strings.md).
`lowerAscii` makes a pasted checksummed address compare equal to the
lowercase view, and makes an `appCode` comparison case-insensitive: `==` is
not, and the view keeps the code as the wallet wrote it.

```
when: order.sellToken == "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".lowerAscii()
when: order.appData.?appCode.orValue("").lowerAscii() == "trust wallet"
```

### Lists

Each entry of the lists map is a set of strings under its name: a CEL map of
each member to `true`, so `in` is a lookup whatever the size of the list.
`size()` and the macros work on its members, in no set order; indexing and
`+` do not. Hex members are lowercased
when the set is built, as are the hex strings in `order`, so address case
does not matter. The names `order`, `now` and `math` are reserved.

```
when: order.sellToken in stablecoins && order.buyToken in stablecoins
when: jit_makers.exists(m, m == order.owner || m == order.receiver)
```

### `now`

The time passed to `RuleSet::evaluator` as a CEL timestamp, the same for
every order evaluated through it.
It compares with `timestamp("…")` and adds or subtracts a `duration("…")`.
Duration units are `h`, `m`, `s`, `ms`, `us` and `ns`; there is no `d`.

```
when: now < timestamp("2026-12-01T00:00:00Z")
when: now > timestamp(order.creationDate) + duration("24h")
```

## Names bound per order

`Evaluator::evaluate` binds these in a child scope. The `Evaluation` holds
that scope and drops it with itself.

### `order`

The fields of the API order that a fee can depend on, under the API names
except for the app data (see `order.appData`), built field by field in
`order_view/mod.rs`. Amounts are doubles, whole numbers
(`validTo`, `validFrom`, `ethflowData.userValidTo` and the basis points of
`appData.metadata.partnerFee`) are `uint`s and hex is lowercase. An order with every field set looks like this (hashes shortened):

```json
{
  "owner": "0x40a50cf069e992aa4536211b23f286ef88752187",
  "creationDate": "2026-10-28T14:03:11.520Z",
  "sellToken": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
  "buyToken": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
  "receiver": "0x0000000000000000000000000000000000000000",
  "sellAmount": 2.5e9,
  "buyAmount": 6.21e17,
  "kind": "sell",
  "partiallyFillable": false,
  "signingScheme": "eip712",
  "validTo": 1793284991,
  "validFrom": 1793281391,
  "appData": {
    "appCode": "CoW Swap",
    "metadata": {
      "flashloan": true,
      "partnerFee": [
        { "volumeBps": 50 }
      ]
    }
  },
  "fastPath": false,
  "waitForCow": true,
  "inMarket": true,
  "volume": 2500.0,
  "volatilityBps": 35.0,
  "ethflowData": {
    "userValidTo": 1793284991
  }
}
```

`inMarket` is `OrderView::in_market` as the host passes it. The engine does not
check it: the host must pass false when the order has no quote.

`volume` is the size of the order in USD, as a double. The engine computes
it from the amount that the order fixes: the `sellAmount` of a sell order and
the `buyAmount` of a buy order. The other amount is only a limit that the user
sets, so it does not measure the order. A threshold on `volume` needs no list
of tokens, and it is the same amount on each chain.

The engine converts the amount with `OrderView::native_prices` as the host
passes them: the native price of the token and the native price of USD. The
price of USD comes from the token that `usd-reference-token` names in
`[fee-engine]`, e.g. USDC. The section must set it. `volume` is absent when
the host has no price for the token or for USD: read it with `.?`. The hosts pass:

- Autopilot auction: the auction's native prices.
- Autopilot fast path: the prices stored with the quote's competition.
- Orderbook quote: the prices the quote was computed with.
- Orderbook order placement (fast-path check): the prices of the order's
  quote, which the database stores with it.

The autopilot stores a price as an integer number of native atoms per 1e18
token atoms. The orderbook rounds its prices in the same way, so both
services give a rule the same volume for the same quote.

The quote and the auction get their prices from different estimators at
different times. An order near a threshold can therefore match one rule
when quoted and another in the auction, as with `inMarket`.

```
when: order.?volume.orValue(0.0) >= 100000.0
fee:  volume(1)
```

`volatilityBps` is how much the price of the order's token pair moves, in basis
points, as a double. The engine does not compute it: it is
`OrderView::volatility_bps` as the host passes it. The engine does not check
the direction of the pair. The host must give an order that sells A for B the
value of an order that sells B for A.

`volatilityBps` is absent when the host has no value for the pair: read it with
`.?`. No host passes a value yet.

```
when: order.?volatilityBps.orValue(0.0) >= 50.0 && order.?volume.orValue(0.0) >= 100000.0
fee:  volume(3)
```

`fastPath` and `waitForCow` are the execution modes the order asks for with
the `enableFastPath` and `enableWaitForCow` app-data flags; at most one is
true. `waitForCow` is also false while the host runs no canonical batches
(`OrderView::canonical_batches`): such an order then trades as a regular
order, so it pays the fee of one.

Execution state (`executed*`, `status`, `invalidated`, `availableBalance`,
`gasCost`), settlement fields (`signature`, `interactions`,
`settlementContract`), legacy fields (`class`, `isLiquidityOrder`), fields no
fee has depended on (`uid`, `feeAmount`, the token balances, the onchain
placement) and the quote are not in the view: a quote request has no quote, so a fee that read it
could not be quoted. An unset `receiver` is the zero address. Other optional
fields are absent when unset, not `null`. Reach one with the optional
operator `.?`: it yields an absent value instead of failing and
reaches through an optional parent, so `order.?ethflowData.userValidTo`
reads on any order, where `order.ethflowData.userValidTo` needs a
`has(order.ethflowData)` guard first. End the chain with `.orValue(d)` for a
plain value, `.hasValue()` for a bool, or `.optMap(x, …)` to compute over it.

A `uint` compares with any number, but arithmetic needs `uint` operands,
so write `order.validTo - 3600u` or `int(order.validTo) - 3600`, not
`order.validTo - 3600`. `timestamp(int(order.validTo))` makes a timestamp
of it.

```
when: order.kind == "sell" && order.signingScheme == "eip1271" && order.sellAmount > 1e21
when: timestamp(int(order.validTo)) - now > duration("1h")
when: order.?ethflowData.hasValue()
when: order.waitForCow
fee:  order.inMarket ? price_improvement(50, 100) : surplus(50, 100)
```

A hex literal compares equal to the view only in lowercase: write it so, or
call `lowerAscii()` on it. Addresses belong in lists, where case does not
matter.

### `order.appData`

`OrderView::app_data`: the app data a fee can depend on, which the host
copies from the protocol's parsed document, plus its `appCode`. The engine
reads no app-data text. In the order the API returns, `appData` is the hash
and `fullAppData` is the document as text; the view has the parsed document
as `appData`, and no hash.

The order above shows every field: the `appCode`, `metadata.flashloan`
as `true` when the document asks for a flashloan, and `metadata.partnerFee`.
No other key of the document is here, hooks and wrappers included. The host
passes `AppData::default()` and no partner fees when the order has no
document or the protocol cannot parse it. `appData`, `appData.metadata` and
`metadata.partnerFee` are always present; every other field under them is
optional, so reach it with `.?` or guard it with `has`.

`metadata.partnerFee` is the list of the document's partner fees, also when
the document has one fee or none. Each fee has the keys of its kind under
the app-data schema's names, without the `recipient`:

- volume: `volumeBps`
- surplus: `surplusBps` and `maxVolumeBps`
- price improvement: `priceImprovementBps` and `maxVolumeBps`

Guard each key with `has`: a document can hold any kind. The keys are
`uint`s, so arithmetic needs `uint` operands (`fee.volumeBps * 2u`) or a
conversion. These are the fees as the document asks for them; the engine
caps them apart (see `partner_fees` under Outcome).

`metadata.enableFastPath`, `metadata.enableWaitForCow` and
`metadata.validFrom` are not here: read `order.fastPath`, `order.waitForCow`
and `order.validFrom`, which hold the values in effect.

`appCode` is free text in the case the wallet chose, and the same wallet
does not always choose the same. Compare it through `lowerAscii()` against
a lowercase literal; a plain `==` against a mixed-case literal matches only
that spelling.

```
when: order.appData.?appCode.orValue("").lowerAscii() == "cow swap"
when: has(order.appData.metadata.flashloan)
when: order.appData.metadata.partnerFee.exists(fee, has(fee.volumeBps) && fee.volumeBps >= 50)
```

## Outcome

`Evaluator::evaluate` returns an `Evaluation`, and logs nothing itself. One
`Evaluator` can serve many threads; each order gets its own `Evaluation`.

- As an iterator, the `Evaluation` gives a `Match { rule, fees }` for each
  rule whose `when` held, in rule order. `next()` gives the first match. No
  match means the order pays no protocol fee.
- `skipped`: every rule that failed to evaluate, in rule order, each with
  the field (`when` or `fee`) and the `RuleError`. It holds only the rules
  that ran, so read it after the last match you need. A rule whose `when`
  held but whose `fee` failed is skipped, and the iteration goes on to the
  next rule. The caller decides how to log or count them.
- `partner_fees`: the fees `OrderView::partner_fees` asks for, in app-data
  order, also when no rule matched. The caller charges them with the fees of
  the match it picks: the autopilot takes all volume fees first, then the
  others, each time the match's fees before the partner's. They are capped by
  `max-volume-bps` as the autopilot caps them; a fee past the cap stays, with a
  zero volume share or volume cap. Without `[partner-fees]` the list is empty.
