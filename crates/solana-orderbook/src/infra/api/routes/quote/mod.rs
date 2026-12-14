//! The quote endpoint: what one order would trade for right now.

pub mod dto;

use {
    self::costs::Costs,
    super::mint::{ensure_settleable, token_mints},
    crate::infra::{
        api::{Sponsoring, State, ValidationParameters, error, extract},
        db,
        prices,
        quoter,
        verifier::Verifier,
    },
    app_data::OrderCreationAppData,
    axum::{Json, http::StatusCode},
    chain_types::{Amount, ChainTypes, solana::Solana},
    chrono::{DateTime, Utc},
    configs::fee_factor::FeeFactor,
    cow_settlement_interface::{
        data::intent::ENCODED_NATIVE_SOL_TRANSFER,
        token_program::TokenProgram,
    },
    database::{byte_array::ByteArray, solana::OrderKind},
    event_bus_dto::{
        QueryFields,
        QuoteComputedEvent,
        QuoteRequestedEvent,
        WinningPriceEstimateEvent,
        quote_requested::PriceQuality as EventPriceQuality,
    },
    futures::TryFutureExt,
    serde::Serialize,
    serde_with::{DisplayFromStr, serde_as},
    solana_sdk::{
        account::Account,
        pubkey::Pubkey,
        rent::Rent,
        signature::Keypair,
        signer::Signer,
        sysvar,
    },
    solana_token::{ata_rent, max_ata_rent, payout_wallet, receivable_token_account},
    spl_associated_token_account_interface::address::get_associated_token_address_with_program_id,
    spl_token_interface::native_mint,
    std::{cmp::Reverse, collections::HashMap, num::NonZero, time::Duration},
    tracing::Instrument,
};

/// How long a quoted order stays valid when the request names no validity.
const DEFAULT_VALIDITY: Duration = Duration::from_secs(30 * 60);

/// TODO: fail the quote on a store error instead, like the EVM orderbook.
const SAVE_TIMEOUT: Duration = Duration::from_secs(3);

/// The error type of a quote without a route or a native price. Driver and
/// price lookup failures answer it too, as the EVM orderbook maps estimator
/// errors.
const NO_LIQUIDITY: &str = "NoLiquidity";

/// Why a quote failed.
#[derive(Debug)]
pub(super) enum Error {
    /// No driver has a route, or a token has no native price.
    NoLiquidity(String),
    /// The execution cost swallows the quoted amount.
    SellAmountDoesNotCoverFee,
    /// Any other failure, as the reply it answers.
    Reply(error::Reply),
}

impl From<error::Reply> for Error {
    fn from(reply: error::Reply) -> Self {
        Self::Reply(reply)
    }
}

impl From<Error> for error::Reply {
    fn from(err: Error) -> Self {
        match err {
            Error::NoLiquidity(description) => {
                error::reply(StatusCode::NOT_FOUND, NO_LIQUIDITY, description)
            }
            Error::SellAmountDoesNotCoverFee => error::reply(
                StatusCode::BAD_REQUEST,
                "SellAmountDoesNotCoverFee",
                "the quoted amount does not cover the execution cost",
            ),
            Error::Reply(reply) => reply,
        }
    }
}

/// A failure a retry may fix: a driver that failed, a quote the verification
/// dropped, a rate-limited price lookup. The reply is the `NoLiquidity` one,
/// the error is not [`Error::NoLiquidity`].
fn unavailable(description: impl Into<String>) -> Error {
    Error::Reply(error::reply(
        StatusCode::NOT_FOUND,
        NO_LIQUIDITY,
        description,
    ))
}

/// Handle `POST /api/v1/quote`.
pub async fn quote(
    state: axum::extract::State<State>,
    extract::Json(request): extract::Json<dto::Request>,
) -> Result<Json<dto::Response>, error::Reply> {
    let now = Utc::now();
    let now_secs = u32::try_from(now.timestamp()).unwrap_or(u32::MAX);
    // Fixed before validation so the value checked is the value returned.
    let valid_to = match request.validity {
        Some(dto::Validity::ValidTo(valid_to)) => valid_to,
        Some(dto::Validity::ValidFor(seconds)) => now_secs.saturating_add(seconds),
        None => now_secs.saturating_add(DEFAULT_VALIDITY.as_secs() as u32),
    };
    validate(&request, valid_to, now_secs, &state.validation())?;
    let payout = receiver_payout_wallet(state.sponsoring(), &request).await;
    state
        .refuse_banned_users(
            std::iter::once(request.from)
                .chain(request.receiver)
                .chain(payout),
        )
        .await?;
    let stored = match &request.app_data {
        OrderCreationAppData::Hash { hash } => super::app_data::find(state.pool(), *hash)
            .await
            .map_err(|err| {
                tracing::error!(?err, "app data lookup failed");
                error::reply(StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError", "")
            })?,
        _ => None,
    };
    let document = super::app_data::resolve(
        &request.app_data,
        stored.as_deref(),
        None,
        state.app_data_size_limit(),
    )?;
    let app_code = ::app_data::app_code(document.as_bytes());
    emit_quote_requested_event(&state, &request, app_code.clone());
    let quoted = compute(&state, &request, now).await?;
    // An order placed on the quote buys the quoted amount, so a native payout
    // its wallet cannot take is refused. The competition is worth having for
    // a quote this rejects.
    if let Err(reply) =
        check_native_payout(state.sponsoring(), &request, quoted.amounts.buy_amount).await
    {
        quoted.log(None);
        return Err(reply);
    }
    // A fast quote is not stored. A failed insert answers without an id
    // instead of failing the quote: placement quotes an order without a
    // usable id again.
    let id = match request.price_quality {
        dto::PriceQuality::Fast => None,
        dto::PriceQuality::Optimal | dto::PriceQuality::Verified => {
            let row = quoted.row(&request);
            let save = db::save_quote(state.pool(), &row);
            match tokio::time::timeout(SAVE_TIMEOUT, save).await {
                Ok(Ok(id)) => Some(id),
                Ok(Err(err)) => {
                    tracing::error!(?err, "quote insert failed");
                    None
                }
                Err(_) => {
                    tracing::error!("quote insert timed out");
                    None
                }
            }
        }
    };
    let response = dto::Response {
        quote: dto::Quote {
            sell_token: request.sell_token,
            buy_token: request.buy_token,
            receiver: request.receiver,
            sell_amount: quoted.amounts.sell_amount,
            buy_amount: quoted.amounts.buy_amount,
            valid_to,
            // A document answers with its hash alongside.
            app_data: match &request.app_data {
                OrderCreationAppData::Full { full } => OrderCreationAppData::Both {
                    full: full.clone(),
                    expected: request.app_data.hash(),
                },
                app_data => app_data.clone(),
            },
            fee_amount: quoted.amounts.fee_amount,
            costs: dto::Costs {
                token: quoted.cost_token,
                network_fees: quoted.costs.network_fees(),
                buy_token_ata_costs: quoted.costs.buy_token_ata_costs(),
                protocol_fee: quoted.costs.protocol_fee(),
                total: quoted.costs.total(),
            },
            kind: quoted.kind,
            partially_fillable: false,
        },
        from: request.from,
        expiration: quoted.expiration,
        id,
        verified: quoted.route.verified,
        funder: state.sponsoring().map(|sponsoring| sponsoring.funder),
        protocol_fee_bps: quoted.volume_fee.map(|factor| factor.to_bps_str()),
    };
    quoted.log(id);
    observe::event_bus::publish_event(QuoteComputedEvent {
        quote_id: id,
        app_code,
        verified: response.verified,
    });
    Ok(Json(response))
}

/// Emit the `quoteRequested` event of a quote request about to compete. The
/// token symbols are read in the background, so a slow RPC node delays only
/// the event and not the quote.
fn emit_quote_requested_event(state: &State, request: &dto::Request, app_code: Option<String>) {
    let (kind, amount) = request.side.kind_and_amount();
    let mut event = QuoteRequestedEvent {
        query: query_fields(request.sell_token, request.buy_token, kind, amount),
        from: request.from.to_string(),
        app_code,
        sell_token_symbol: None,
        buy_token_symbol: None,
        price_quality: match request.price_quality {
            dto::PriceQuality::Fast => EventPriceQuality::Fast,
            dto::PriceQuality::Optimal => EventPriceQuality::Optimal,
            dto::PriceQuality::Verified => EventPriceQuality::Verified,
        },
    };
    if state.symbols().is_none() {
        observe::event_bus::publish_event(event);
        return;
    }
    let (state, mints) = (state.clone(), [request.sell_token, request.buy_token]);
    let publish = async move {
        if let Some(symbols) = state.symbols() {
            [event.sell_token_symbol, event.buy_token_symbol] = symbols.of(mints).await;
        }
        observe::event_bus::publish_event(event);
    };
    // The span carries the request id the event's envelope reads.
    tokio::spawn(publish.instrument(tracing::Span::current()));
}

fn emit_winning_price_estimate_event(
    request: &CompetitionRequest,
    winner: &quoter::Quote,
    id: Option<i64>,
) {
    observe::event_bus::publish_event(WinningPriceEstimateEvent {
        query: query_fields(
            request.sell_token,
            request.buy_token,
            request.kind,
            request.amount,
        ),
        estimator: winner.driver.clone(),
        solver: Some(winner.solver.to_string()),
        quote_id: id,
    });
}

/// The token query of the quote events.
fn query_fields(
    sell_token: Pubkey,
    buy_token: Pubkey,
    kind: dto::Kind,
    amount: u64,
) -> QueryFields {
    QueryFields {
        sell_token: sell_token.to_string(),
        buy_token: buy_token.to_string(),
        in_amount: amount.to_string(),
        kind: match kind {
            dto::Kind::Sell => event_bus_dto::OrderKind::Sell,
            dto::Kind::Buy => event_bus_dto::OrderKind::Buy,
        },
    }
}

/// The winner of a quote competition, cut by its costs, with the competition
/// to log once the quote is stored.
pub(super) struct Quoted {
    kind: dto::Kind,
    /// The winner as its driver quoted it.
    route: quoter::Quote,
    amounts: Amounts,
    costs: Costs,
    /// The token the costs come out of.
    cost_token: Pubkey,
    /// The volume fee factor in the amounts.
    volume_fee: Option<FeeFactor>,
    expiration: DateTime<Utc>,
    competition: Competition,
}

impl Quoted {
    /// The quote as stored, like the EVM orderbook's: the route at the
    /// amount `request` fixes, with its network fee and the native prices
    /// apart. The buy token account rent and the protocol fee depend on the
    /// order placed on the quote and stay out.
    pub(super) fn row(&self, request: &dto::Request) -> db::Quote {
        let (kind, amount) = request.side.kind_and_amount();
        let (sell_amount, buy_amount, kind) = match kind {
            dto::Kind::Sell => (amount, self.route.buy_amount, OrderKind::Sell),
            dto::Kind::Buy => (self.route.sell_amount, amount, OrderKind::Buy),
        };
        db::Quote {
            sell_token: ByteArray(request.sell_token.to_bytes()),
            buy_token: ByteArray(request.buy_token.to_bytes()),
            sell_amount,
            buy_amount,
            network_fee: self.route.network_fee,
            sell_token_price: self.competition.metadata.sell_token_price,
            buy_token_price: self.competition.metadata.buy_token_price,
            kind,
            solver: ByteArray(self.route.solver.to_bytes()),
            verified: self.route.verified,
            expiration: self.expiration,
        }
    }

    /// The quoted order's execution cost in the token it does not fix: the
    /// network fee and the buy token account rent.
    pub(super) fn execution_cost(&self) -> u64 {
        self.costs.execution_cost()
    }

    /// Log the competition and emit its winner under the id the store gave
    /// the quote, `None` for one not stored.
    pub(super) fn log(mut self, id: Option<i64>) {
        self.competition.metadata.quote_id = id;
        emit_winning_price_estimate_event(&self.competition.request, &self.route, id);
        log_competition(&self.competition);
    }
}

/// Quote `request` at `now`: every driver's route, netted of the network fee,
/// the buy token account rent and the volume fee at the native prices, the
/// best one cut into the amounts to answer. [`Error::NoLiquidity`] when no
/// driver has a route or a token has no native price,
/// [`Error::SellAmountDoesNotCoverFee`] when the costs swallow the amount,
/// otherwise the reply of what failed: a driver, a price lookup, or a mint or
/// buy token account check.
pub(super) async fn compute(
    state: &State,
    request: &dto::Request,
    now: DateTime<Utc>,
) -> Result<Quoted, Error> {
    let buy_program = check_mints(state.sponsoring(), request).await?;
    let (kind, amount) = request.side.kind_and_amount();
    // Only a verified quote is simulated.
    let verifier = match request.price_quality {
        dto::PriceQuality::Verified => state.verifier(),
        dto::PriceQuality::Fast | dto::PriceQuality::Optimal => None,
    };
    // A fresh wallet owns the quoted order, so no real balance or existing
    // account sways the simulation.
    let owner = verifier.map(|_| Keypair::new().pubkey());
    let order = quoter::Order {
        sell_token: request.sell_token,
        buy_token: request.buy_token,
        amount,
        kind: match kind {
            dto::Kind::Sell => quoter::Kind::Sell,
            dto::Kind::Buy => quoter::Kind::Buy,
        },
        owner,
        from: request.from,
    };
    let quotes = async {
        let no_route = "no route found";
        // A fast quote takes the first drivers to answer, the others wait
        // for every driver.
        let early_return = match request.price_quality {
            dto::PriceQuality::Fast => Some(state.fast_results_required()),
            dto::PriceQuality::Optimal | dto::PriceQuality::Verified => None,
        };
        state
            .quoter()
            .quotes(&order, early_return, verifier)
            .await
            .map_err(|err| match err {
                quoter::Error::NoLiquidity => Error::NoLiquidity(no_route.to_owned()),
                quoter::Error::DriverFailed => unavailable(no_route),
            })
    };
    // The autopilot leaves an order on a token no estimator prices out of
    // every auction, so the quote fails before such an order is placed.
    let prices = state.prices();
    let price = |token| async move {
        prices
            .price(token)
            .await
            .map_err(|err| price_error(token, err))
    };
    let (quotes, buy_token_ata_costs, sell_price, buy_price) = futures::try_join!(
        quotes,
        buy_account_rent(state.sponsoring(), request, buy_program).map_err(Error::Reply),
        price(request.sell_token),
        price(request.buy_token),
    )?;
    // The cost comes out of the side the trader does not fix, the side the
    // driver cuts at settlement.
    let (token, price) = match kind {
        dto::Kind::Sell => (request.buy_token, buy_price),
        dto::Kind::Buy => (request.sell_token, sell_price),
    };
    let price =
        NonZero::new(price).ok_or_else(|| price_error(token, prices::Error::NoLiquidity))?;
    // The fee answers in the sell token, so the sell token needs a price too.
    let sell_token_price = NonZero::new(sell_price)
        .ok_or_else(|| price_error(request.sell_token, prices::Error::NoLiquidity))?;
    // A fast quote is not accurate enough to honor or store, so it expires
    // at once.
    let fast = matches!(request.price_quality, dto::PriceQuality::Fast);
    let expiration = if fast {
        DateTime::<Utc>::UNIX_EPOCH
    } else {
        now + state.quote_expiry()
    };
    let prefer_verified = verifier.is_some_and(Verifier::prefers_verified);
    let volume_fee = state.volume_fee(now);
    let ranked = rank(
        quotes,
        kind,
        buy_token_ata_costs,
        price,
        volume_fee,
        prefer_verified,
    );
    // Built before the winner is taken, so a competition without one is on the
    // record too. Logged after the insert, which is what gives it an id.
    let competition = competition(
        request,
        kind,
        amount,
        CompetitionMetadata {
            quote_id: None,
            sell_token_price: sell_price,
            buy_token_price: buy_price,
            buy_token_ata_rent: buy_token_ata_costs,
            volume_fee_factor: volume_fee.map(|factor| factor.get()),
            expiration,
        },
        &ranked,
    );
    let Some((route, (quoted, costs))) = ranked
        .into_iter()
        .next()
        .and_then(|(route, netted)| Some((route, netted?)))
    else {
        log_competition(&competition);
        return Err(Error::SellAmountDoesNotCoverFee);
    };
    let Some((amounts, costs)) = amounts(
        &request.side,
        &route,
        &quoted,
        costs,
        volume_fee,
        sell_token_price,
        buy_price,
    ) else {
        log_competition(&competition);
        return Err(Error::SellAmountDoesNotCoverFee);
    };
    route.count_win(order.kind);
    Ok(Quoted {
        kind,
        route,
        amounts,
        costs,
        cost_token: token,
        volume_fee,
        expiration,
        competition,
    })
}

/// The execution cost of the order `request` describes when placed on a
/// stored quote with `network_fee`: that fee and the rent of the order's buy
/// token account, as a fresh quote of the order would cost them at `price`,
/// the native price of the token the order does not fix. `None` when the cost
/// does not fit.
pub(super) async fn order_cost(
    sponsoring: Option<&Sponsoring>,
    request: &dto::Request,
    network_fee: u64,
    price: NonZero<u64>,
) -> Result<Option<u64>, error::Reply> {
    let buy_program = check_mints(sponsoring, request).await?;
    let rent = buy_account_rent(sponsoring, request, buy_program).await?;
    Ok(execution_costs(network_fee, rent, price).map(|costs| costs.total()))
}

/// Every quote paired with its [`net`] self, best first. With
/// `prefer_verified`, a verified quote ranks ahead of any unverified one
/// whatever its amount. Within each group, quotes that absorb their cost
/// rank first, by netted amount. Only the first quote can win: when it
/// cannot absorb its cost, the quote fails.
fn rank(
    quotes: Vec<quoter::Quote>,
    kind: dto::Kind,
    rent: u64,
    price: NonZero<u64>,
    volume_fee: Option<FeeFactor>,
    prefer_verified: bool,
) -> Vec<(quoter::Quote, Option<(quoter::Quote, Costs)>)> {
    let mut ranked: Vec<_> = quotes
        .into_iter()
        .map(|quote| {
            let netted = net(quote.clone(), kind, rent, price, volume_fee);
            (quote, netted)
        })
        .collect();
    let unverified = |quote: &quoter::Quote| !(prefer_verified && quote.verified);
    match kind {
        dto::Kind::Sell => ranked.sort_by_key(|(quote, netted)| {
            (
                unverified(quote),
                netted.is_none(),
                netted.as_ref().map(|(q, _)| Reverse(q.buy_amount)),
            )
        }),
        dto::Kind::Buy => ranked.sort_by_key(|(quote, netted)| {
            (
                unverified(quote),
                netted.is_none(),
                netted.as_ref().map(|(q, _)| q.sell_amount),
            )
        }),
    }
    ranked
}

fn log_competition(competition: &Competition) {
    // Strings and integers, so the serialization cannot fail.
    let json = serde_json::to_string(competition).unwrap_or_default();
    tracing::debug!(competition = %json, "computed quote");
}

/// The `computed quote` log line: every driver's answer, best first.
#[derive(Serialize)]
struct Competition {
    request: CompetitionRequest,
    metadata: CompetitionMetadata,
    quotes: Vec<CompetitionQuote>,
}

#[serde_as]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompetitionRequest {
    #[serde_as(as = "DisplayFromStr")]
    from: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    sell_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    buy_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    amount: u64,
    kind: dto::Kind,
    price_quality: dto::PriceQuality,
}

/// What the execution cost and the protocol fee were taken with, so the
/// netted amounts can be recomputed from the quoted ones.
#[serde_as]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompetitionMetadata {
    /// The quote the winner was stored as, which is what an order names when
    /// it is placed. `None` when nothing won, or when the insert failed.
    quote_id: Option<i64>,
    /// The cost comes out of the buy token of a sell order and the sell token
    /// of a buy order, and converts at that token's price.
    #[serde_as(as = "DisplayFromStr")]
    sell_token_price: u64,
    #[serde_as(as = "DisplayFromStr")]
    buy_token_price: u64,
    /// Rent of the buy token account, in lamports. The response reports the
    /// same cost in token atoms, under `costs.buyTokenAtaCosts`.
    #[serde_as(as = "DisplayFromStr")]
    buy_token_ata_rent: u64,
    /// The volume protocol fee factor in force, taken off the leg the costs
    /// left. `None` when no protocol fee is charged.
    volume_fee_factor: Option<f64>,
    /// When the stored quote stops matching an order placed with it.
    expiration: DateTime<Utc>,
}

/// One driver's answer: `sell_amount` and `buy_amount` are after the execution
/// cost and the protocol fee, `quoted_*` as the driver returned them.
#[serde_as]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompetitionQuote {
    driver: String,
    #[serde_as(as = "DisplayFromStr")]
    solver: Pubkey,
    /// `None` when the quote cannot absorb its execution cost.
    #[serde_as(as = "Option<DisplayFromStr>")]
    sell_amount: Option<u64>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    buy_amount: Option<u64>,
    #[serde_as(as = "DisplayFromStr")]
    quoted_sell_amount: u64,
    #[serde_as(as = "DisplayFromStr")]
    quoted_buy_amount: u64,
    /// In lamports.
    #[serde_as(as = "DisplayFromStr")]
    network_fee: u64,
    verified: bool,
    elapsed_ms: u64,
}

fn competition(
    request: &dto::Request,
    kind: dto::Kind,
    amount: u64,
    metadata: CompetitionMetadata,
    ranked: &[(quoter::Quote, Option<(quoter::Quote, Costs)>)],
) -> Competition {
    Competition {
        request: CompetitionRequest {
            from: request.from,
            sell_token: request.sell_token,
            buy_token: request.buy_token,
            amount,
            kind,
            price_quality: request.price_quality,
        },
        metadata,
        quotes: ranked
            .iter()
            .map(|(quote, netted)| CompetitionQuote {
                driver: quote.driver.clone(),
                solver: quote.solver,
                sell_amount: netted.as_ref().map(|(q, _)| q.sell_amount),
                buy_amount: netted.as_ref().map(|(q, _)| q.buy_amount),
                quoted_sell_amount: quote.sell_amount,
                quoted_buy_amount: quote.buy_amount,
                network_fee: quote.network_fee,
                verified: quote.verified,
                elapsed_ms: quote.elapsed.as_millis().try_into().unwrap_or(u64::MAX),
            })
            .collect(),
    }
}

mod costs {
    /// A quote's execution cost and protocol fee in the token they come out
    /// of. Only [`Costs::new`] builds one, so the sum always fits.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Costs {
        network_fees: u64,
        buy_token_ata_costs: u64,
        protocol_fee: u64,
    }

    impl Costs {
        /// `None` when the sum does not fit.
        pub(super) fn new(
            network_fees: u64,
            buy_token_ata_costs: u64,
            protocol_fee: u64,
        ) -> Option<Self> {
            network_fees
                .checked_add(buy_token_ata_costs)?
                .checked_add(protocol_fee)?;
            Some(Self {
                network_fees,
                buy_token_ata_costs,
                protocol_fee,
            })
        }

        /// These costs with `protocol_fee` instead. `None` when the sum does
        /// not fit.
        pub(super) fn with_protocol_fee(self, protocol_fee: u64) -> Option<Self> {
            Self::new(self.network_fees, self.buy_token_ata_costs, protocol_fee)
        }

        pub(super) fn network_fees(&self) -> u64 {
            self.network_fees
        }

        pub(super) fn buy_token_ata_costs(&self) -> u64 {
            self.buy_token_ata_costs
        }

        /// The volume fee the driver takes at settlement.
        pub(super) fn protocol_fee(&self) -> u64 {
            self.protocol_fee
        }

        /// The network fees and the buy token account rent.
        pub(super) fn execution_cost(&self) -> u64 {
            self.network_fees + self.buy_token_ata_costs
        }

        /// The sum, what the quote is cut by.
        pub(super) fn total(&self) -> u64 {
            self.execution_cost() + self.protocol_fee
        }
    }
}

/// The amounts of the answer in the EVM shape: `fee_amount` is the execution
/// cost as the sell token, `sell_amount` and `buy_amount` what the trader
/// trades net of it, with the protocol fee in them. An order placed on the
/// quote sells the sell amount plus the fee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Amounts {
    sell_amount: u64,
    buy_amount: u64,
    fee_amount: u64,
}

/// The amounts for `side`, from `route` as the driver quoted it, `quoted` net
/// of `costs`, and the native prices, with the costs the answer reports. As
/// on EVM, the fee is the execution cost alone and the protocol fee is in the
/// amounts. A buy order's costs are already in the sell token: the protocol
/// fee goes on the route's sell amount. A sell order's costs come out of the
/// buy token, so the fee converts at the two prices, rounded up against the
/// trader. A `sellAmountBeforeFee` amount pays the fee from itself and buys
/// the netted amount. A `sellAmountAfterFee` amount pays the fee on top and
/// buys the route's amount less the protocol fee on it. `None` when the fee
/// swallows the amount or the amount with the fee on top does not fit.
fn amounts(
    side: &dto::Side,
    route: &quoter::Quote,
    quoted: &quoter::Quote,
    costs: Costs,
    volume_fee: Option<FeeFactor>,
    sell_price: NonZero<u64>,
    buy_price: u64,
) -> Option<(Amounts, Costs)> {
    let execution_cost = costs.execution_cost();
    match side {
        dto::Side::Buy { .. } => Some((
            Amounts {
                sell_amount: route.sell_amount.checked_add(costs.protocol_fee())?,
                buy_amount: quoted.buy_amount,
                fee_amount: execution_cost,
            },
            costs,
        )),
        dto::Side::Sell { sell_amount } => {
            // The cost's worth as the sell token: in lamports times the price
            // denominator, over the sell price, rounded up.
            let worth = u128::from(execution_cost) * u128::from(buy_price);
            let fee_amount = u64::try_from(worth.div_ceil(u128::from(sell_price.get()))).ok()?;
            match sell_amount {
                dto::SellAmount::BeforeFee { value } => Some((
                    Amounts {
                        sell_amount: value.checked_sub(fee_amount).filter(|net| *net > 0)?,
                        buy_amount: quoted.buy_amount,
                        fee_amount,
                    },
                    costs,
                )),
                dto::SellAmount::AfterFee { value } => {
                    // The fee on top buys the execution cost back, so the
                    // driver takes its fee off the route's amount.
                    let protocol_fee = match volume_fee {
                        Some(factor) => route.buy_amount.try_mul_f64(factor.get()).ok()?,
                        None => 0,
                    };
                    // An order placed on the quote signs the sum, so it has
                    // to fit.
                    value.checked_add(fee_amount)?;
                    Some((
                        Amounts {
                            sell_amount: *value,
                            buy_amount: route.buy_amount.checked_sub(protocol_fee)?,
                            fee_amount,
                        },
                        costs.with_protocol_fee(protocol_fee)?,
                    ))
                }
            }
        }
    }
}

/// `quote` with its execution cost, `rent` plus its own network fee, and then
/// the volume protocol fee at `factor`, taken out of the side the trader does
/// not fix: a sell order delivers less buy token, a buy order pulls more sell
/// token. Each cost converts at `price` on its own, rounded up against the
/// trader. The fee is the factor's share of the leg the cost left, the leg
/// the driver takes it from at settlement, computed as the driver computes
/// it. `None` when the amount cannot absorb the cost.
fn net(
    quote: quoter::Quote,
    kind: dto::Kind,
    rent: u64,
    price: NonZero<u64>,
    factor: Option<FeeFactor>,
) -> Option<(quoter::Quote, Costs)> {
    let execution = execution_costs(quote.network_fee, rent, price)?;
    let costs = execution.total();
    let fee = |leg: u64| match factor {
        Some(factor) => leg.try_mul_f64(factor.get()).ok(),
        None => Some(0),
    };
    let (quote, protocol_fee) = match kind {
        dto::Kind::Sell => {
            let cut = quote
                .buy_amount
                .checked_sub(costs)
                .filter(|delivered| *delivered > 0)?;
            let protocol_fee = fee(cut)?;
            (
                quoter::Quote {
                    buy_amount: cut.checked_sub(protocol_fee)?,
                    ..quote
                },
                protocol_fee,
            )
        }
        dto::Kind::Buy => {
            let cut = quote.sell_amount.checked_add(costs)?;
            let protocol_fee = fee(cut)?;
            (
                quoter::Quote {
                    sell_amount: cut.checked_add(protocol_fee)?,
                    ..quote
                },
                protocol_fee,
            )
        }
    };
    Some((quote, execution.with_protocol_fee(protocol_fee)?))
}

/// The execution cost of a route in the token priced at `price`, without a
/// protocol fee: `network_fee` and `rent`, each converted on its own. `None`
/// when the sum does not fit.
fn execution_costs(network_fee: u64, rent: u64, price: NonZero<u64>) -> Option<Costs> {
    Costs::new(in_token(network_fee, price)?, in_token(rent, price)?, 0)
}

/// What `lamports` are worth in the token priced at `price`, rounded up.
/// `None` past `u64::MAX`.
fn in_token(lamports: u64, price: NonZero<u64>) -> Option<u64> {
    let atoms = (u128::from(lamports) * u128::from(Solana::NATIVE_PRICE_DENOMINATOR))
        .div_ceil(u128::from(price.get()));
    u64::try_from(atoms).ok()
}

/// An unpriced token is no liquidity, a rate-limited lookup answers the
/// same, anything else is the autopilot misbehaving.
fn price_error(token: Pubkey, err: prices::Error) -> Error {
    let no_price = format!("no native price for {token}");
    match err {
        prices::Error::NoLiquidity => Error::NoLiquidity(no_price),
        prices::Error::RateLimited => unavailable(no_price),
        prices::Error::Internal(err) => {
            tracing::error!(?err, %token, "native price lookup failed");
            error::reply(StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError", "").into()
        }
    }
}

/// Reject a mint the settlement program cannot move, and tell the buy mint's
/// token program. The chain read goes through the sponsoring RPC client, so
/// the check is skipped without sponsoring and when the read fails: placement
/// and the autopilot check the mints again.
async fn check_mints(
    sponsoring: Option<&Sponsoring>,
    request: &dto::Request,
) -> Result<BuyProgram, error::Reply> {
    let Some(sponsoring) = sponsoring else {
        return Ok(BuyProgram::new(request, None));
    };
    let mints: Vec<Pubkey> = token_mints(request.sell_token, request.buy_token).collect();
    let lookup = sponsoring.mints.lookup(mints.iter().copied());
    match sponsoring.rpc.multiple_accounts(lookup.unread()).await {
        Ok(accounts) => {
            let verdicts = lookup.resolve(&accounts);
            ensure_settleable(&verdicts, mints)?;
            let program = verdicts
                .get(&request.buy_token)
                .copied()
                .and_then(Result::ok);
            Ok(BuyProgram::new(request, program))
        }
        Err(err) => {
            tracing::warn!(?err, "mint lookup failed, quoting unchecked");
            Ok(BuyProgram::new(request, None))
        }
    }
}

/// The buy mint's token program, as far as the quote's mint check knows it.
#[derive(Clone, Copy, Debug)]
enum BuyProgram {
    /// A native SOL buy pays out to a wallet, not a token account.
    Native,
    Known(TokenProgram),
    /// No sponsoring RPC to read the mints, or the read failed.
    Unread,
}

impl BuyProgram {
    fn new(request: &dto::Request, program: Option<TokenProgram>) -> Self {
        if request.buy_token == ENCODED_NATIVE_SOL_TRANSFER {
            Self::Native
        } else {
            program.map_or(Self::Unread, Self::Known)
        }
    }
}

/// The rent of the quoted order's buy token account, zero when the payout
/// lands in an existing one. An existing account that cannot take the payout
/// is refused: the settlement's idempotent creation leaves it as is, so the
/// order would never fill. A native SOL buy pays out to a wallet. An
/// anonymous quote without a `receiver` names no account to read and is
/// priced as if it were missing, as an unverified EVM quote keeps the full
/// fee. The read fetches the buy mint again, as the verdict cache keeps no
/// account data and the mint's extensions size the account, and the rent
/// sysvar, as the SDK's default rent is above the cluster's.
async fn buy_account_rent(
    sponsoring: Option<&Sponsoring>,
    request: &dto::Request,
    buy_program: BuyProgram,
) -> Result<u64, error::Reply> {
    if matches!(buy_program, BuyProgram::Native) {
        return Ok(0);
    }
    let (Some(sponsoring), BuyProgram::Known(program)) = (sponsoring, buy_program) else {
        return Ok(max_ata_rent(&Rent::default()));
    };
    let mint = &request.buy_token;
    let [recipient, ata] = buy_token_account_candidates(request, program);
    let addresses = if recipient == Pubkey::default() {
        vec![*mint, sysvar::rent::ID]
    } else {
        vec![recipient, ata, *mint, sysvar::rent::ID]
    };
    let accounts = match sponsoring.rpc.multiple_accounts(addresses).await {
        Ok(accounts) => accounts,
        Err(err) => {
            tracing::warn!(?err, "buy token account lookup failed, charging its rent");
            return Ok(max_ata_rent(&Rent::default()));
        }
    };
    if let Some(account) = accounts.get(&recipient)
        && recipient_receives(recipient, account, mint)?
    {
        return Ok(0);
    }
    let rent = read_ata_rent(&accounts, mint);
    match accounts.get(&ata) {
        Some(account) => ata_rent_owed(ata, account, mint, rent),
        None => Ok(rent),
    }
}

/// Whether the payout lands at `recipient`: any token account the settlement's
/// plain transfer of `mint` can credit, whoever owns it. One it cannot is
/// refused.
fn recipient_receives(
    recipient: Pubkey,
    account: &Account,
    mint: &Pubkey,
) -> Result<bool, error::Reply> {
    if receivable_token_account(account, mint) {
        return Ok(true);
    }
    // A token account of another mint, frozen, or refusing plain credits is
    // no wallet whose associated token account could take the payout.
    if TokenProgram::try_from(&account.owner).is_ok() {
        return Err(invalid_buy_token_account(
            recipient,
            "cannot receive the payout",
        ));
    }
    Ok(false)
}

fn read_ata_rent(accounts: &HashMap<Pubkey, Account>, mint: &Pubkey) -> u64 {
    let rent = accounts
        .get(&sysvar::rent::ID)
        .and_then(|account| account.deserialize_data::<Rent>().ok())
        .unwrap_or_default();
    accounts
        .get(mint)
        .and_then(|mint| ata_rent(&rent, mint))
        .unwrap_or_else(|| max_ata_rent(&rent))
}

fn ata_rent_owed(
    ata: Pubkey,
    account: &Account,
    mint: &Pubkey,
    rent: u64,
) -> Result<u64, error::Reply> {
    if receivable_token_account(account, mint) {
        return Ok(0);
    }
    // Only the ATA program allocates at its address: anything there but a
    // system account's lamports, which the creation tops up to the minimum,
    // is a token account it leaves as is.
    if account.owner != solana_system_interface::program::ID || !account.data.is_empty() {
        return Err(invalid_buy_token_account(ata, "cannot receive the payout"));
    }
    Ok(rent.saturating_sub(account.lamports))
}

fn invalid_buy_token_account(account: Pubkey, reason: &str) -> error::Reply {
    error::reply(
        StatusCode::BAD_REQUEST,
        "InvalidBuyTokenAccount",
        format!("the buy token account {account} {reason}"),
    )
}

fn buy_token_account_candidates(request: &dto::Request, program: TokenProgram) -> [Pubkey; 2] {
    let recipient = request.receiver.unwrap_or(request.from);
    let ata = associated_token_account(&recipient, &request.buy_token, program);
    [recipient, ata]
}

fn associated_token_account(owner: &Pubkey, mint: &Pubkey, program: TokenProgram) -> Pubkey {
    get_associated_token_address_with_program_id(owner, mint, &program.address())
}

/// Reject a native SOL buy whose payout would leave its wallet under the
/// rent-exempt minimum, checked as fill-or-kill since the quote names no fill
/// policy. Only a payout an empty wallet cannot take reads the wallet, through
/// the sponsoring RPC client. Without sponsoring, or when the read fails, the
/// wallet counts as empty.
async fn check_native_payout(
    sponsoring: Option<&Sponsoring>,
    request: &dto::Request,
    buy_amount: u64,
) -> Result<(), error::Reply> {
    if request.buy_token != ENCODED_NATIVE_SOL_TRANSFER
        || super::receivable_native_payout(None, buy_amount, false)
    {
        return Ok(());
    }
    let wallet = request.receiver.unwrap_or(request.from);
    let account = match sponsoring {
        Some(sponsoring) => match sponsoring.rpc.multiple_accounts([wallet]).await {
            Ok(mut accounts) => accounts.remove(&wallet),
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "native buy wallet lookup failed, assuming it is empty"
                );
                None
            }
        },
        None => None,
    };
    if super::receivable_native_payout(account.as_ref(), buy_amount, false) {
        return Ok(());
    }
    Err(error::reply(
        StatusCode::BAD_REQUEST,
        "InvalidNativeBuy",
        "a native SOL buy must leave its wallet rent-exempt",
    ))
}

/// The wallet that owns `receiver` when that is a token account. `None` for
/// a native SOL buy, which pays `receiver` itself, without a `receiver`,
/// without sponsoring, or when the read fails. Placement checks it again.
async fn receiver_payout_wallet(
    sponsoring: Option<&Sponsoring>,
    request: &dto::Request,
) -> Option<Pubkey> {
    let (sponsoring, receiver) = (sponsoring?, request.receiver?);
    if request.buy_token == ENCODED_NATIVE_SOL_TRANSFER {
        return None;
    }
    match sponsoring.rpc.multiple_accounts([receiver]).await {
        Ok(accounts) => Some(payout_wallet(
            accounts.get(&receiver),
            &receiver,
            &request.buy_token,
            &receiver,
        )),
        Err(err) => {
            tracing::warn!(?err, "receiver lookup failed, checking only its address");
            None
        }
    }
}

/// The checks an order must pass before it is worth quoting.
fn validate(
    request: &dto::Request,
    valid_to: u32,
    now_secs: u32,
    validation: &ValidationParameters,
) -> Result<(), error::Reply> {
    if same_token(&request.sell_token, &request.buy_token) {
        return Err(error::reply(
            StatusCode::BAD_REQUEST,
            "SameBuyAndSellToken",
            "Buy token is the same as the sell token.",
        ));
    }
    if request.side.kind_and_amount().1 == 0 {
        return Err(error::reply(
            StatusCode::BAD_REQUEST,
            "ZeroAmount",
            "Buy or sell amount is zero.",
        ));
    }
    if valid_to < now_secs.saturating_add(validation.min_validity.as_secs() as u32) {
        return Err(error::reply(
            StatusCode::BAD_REQUEST,
            "InsufficientValidTo",
            "validTo is not far enough in the future",
        ));
    }
    if valid_to > now_secs.saturating_add(validation.max_validity.as_secs() as u32) {
        return Err(error::reply(
            StatusCode::BAD_REQUEST,
            "ExcessiveValidTo",
            "validTo is too far into the future",
        ));
    }
    Ok(())
}

/// Whether a quote trades a token for itself. The System Program ID stands
/// for native SOL only on the buy side, where it counts as wSOL. A SOL sell
/// names the wSOL mint.
fn same_token(sell: &Pubkey, buy: &Pubkey) -> bool {
    sell == buy || (*sell == native_mint::ID && *buy == ENCODED_NATIVE_SOL_TRANSFER)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        chain_types::solana::{IntentHash, Pubkey as ChainPubkey},
        cow_solana_rpc::{Mocks, RpcRequest, SolanaRPC},
        solana_sdk::program_pack::Pack,
        solana_testlib::{
            account_json,
            classic_mint,
            multiple_accounts_json,
            token_2022_mint,
            token_account_json,
        },
        spl_token_interface::state::{Account as TokenAccount, AccountState},
    };

    /// The mainnet rent since SIMD-0437, under the SDK's default.
    fn mainnet_rent() -> Rent {
        Rent::with_lamports_per_byte(5080)
    }

    /// The Rent sysvar account holding [`mainnet_rent`].
    fn rent_account() -> Account {
        Account::new_data(1, &mainnet_rent(), &sysvar::ID).unwrap()
    }

    fn request(from: Pubkey, buy_token: Pubkey, receiver: Option<Pubkey>) -> dto::Request {
        dto::Request {
            from,
            sell_token: native_mint::ID,
            buy_token,
            receiver,
            side: dto::Side::Sell {
                sell_amount: dto::SellAmount::BeforeFee { value: 1 },
            },
            validity: None,
            app_data: Default::default(),
            price_quality: Default::default(),
        }
    }

    fn sponsoring(accounts: serde_json::Value) -> Sponsoring {
        Sponsoring {
            funder: Pubkey::new_unique(),
            settlement_program: cow_settlement_interface::id(),
            rpc: SolanaRPC::new_mock_with_mocks(Mocks::from([(
                RpcRequest::GetMultipleAccounts,
                accounts,
            )])),
            max_priority_fee_lamports: 100_000,
            mints: Default::default(),
            blockhash_catch_up: Duration::ZERO,
            refuse_unfunded_orders: true,
        }
    }

    fn frozen_token_account_json(mint: &Pubkey, owner: &Pubkey) -> serde_json::Value {
        account_json(&token_account(mint, owner, AccountState::Frozen))
    }

    fn token_account(mint: &Pubkey, owner: &Pubkey, state: AccountState) -> Account {
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount {
            mint: *mint,
            owner: *owner,
            state,
            ..TokenAccount::default()
        }
        .pack_into_slice(&mut data);
        Account {
            lamports: 2_039_280,
            owner: spl_token_interface::ID,
            data,
            ..Account::default()
        }
    }

    fn system_account(lamports: u64, data_len: usize) -> Account {
        Account {
            lamports,
            owner: solana_system_interface::program::ID,
            data: vec![0; data_len],
            ..Account::default()
        }
    }

    fn quote(sell_amount: u64, buy_amount: u64, network_fee: u64) -> quoter::Quote {
        quoter::Quote {
            driver: "driver".to_owned(),
            elapsed: Duration::from_millis(1),
            sell_amount,
            buy_amount,
            solver: Pubkey::default(),
            network_fee,
            transaction: None,
            verified: false,
        }
    }

    fn price(native_price: u64) -> NonZero<u64> {
        NonZero::new(native_price).unwrap()
    }

    fn costs(total: u64) -> Costs {
        Costs::new(total, 0, 0).unwrap()
    }

    fn selling(sell_amount: dto::SellAmount) -> dto::Side {
        dto::Side::Sell { sell_amount }
    }

    /// Five atoms of a buy token worth two lamports each are ten lamports,
    /// three and a third atoms of a sell token worth three, so four.
    #[test]
    fn a_sell_orders_fee_is_its_cut_as_the_sell_token_rounded_up() {
        let side = selling(dto::SellAmount::BeforeFee { value: 100 });
        assert_eq!(
            amounts(
                &side,
                &quote(100, 1_000, 0),
                &quote(100, 995, 0),
                costs(5),
                None,
                price(3),
                2
            ),
            Some((
                Amounts {
                    sell_amount: 96,
                    buy_amount: 995,
                    fee_amount: 4,
                },
                costs(5)
            ))
        );
    }

    /// The fee on top covers the cut, so the route's full buy amount stays.
    #[test]
    fn an_after_fee_amount_stays_and_signs_the_fee_on_top() {
        let side = selling(dto::SellAmount::AfterFee { value: 100 });
        assert_eq!(
            amounts(
                &side,
                &quote(100, 1_000, 0),
                &quote(100, 995, 0),
                costs(5),
                None,
                price(3),
                2
            ),
            Some((
                Amounts {
                    sell_amount: 100,
                    buy_amount: 1_000,
                    fee_amount: 4,
                },
                costs(5)
            ))
        );
    }

    #[test]
    fn a_buy_order_pays_its_cut_on_top_of_the_route() {
        let side = dto::Side::Buy {
            buy_amount_after_fee: 1_000,
        };
        assert_eq!(
            amounts(
                &side,
                &quote(1_000, 1_000, 0),
                &quote(1_050, 1_000, 0),
                costs(50),
                None,
                price(1),
                1
            ),
            Some((
                Amounts {
                    sell_amount: 1_000,
                    buy_amount: 1_000,
                    fee_amount: 50,
                },
                costs(50)
            ))
        );
    }

    #[test]
    fn a_fee_that_swallows_the_sell_amount_is_no_quote() {
        for value in [3, 4] {
            let side = selling(dto::SellAmount::BeforeFee { value });
            assert_eq!(
                amounts(
                    &side,
                    &quote(value, 1_000, 0),
                    &quote(value, 995, 0),
                    costs(5),
                    None,
                    price(3),
                    2
                ),
                None,
                "{value}"
            );
        }
    }

    /// An order placed on a `sellAmountAfterFee` quote sells the amount with
    /// the fee on top, which buys the execution cost back, so the driver's
    /// cut leaves the route's amount and its fee on that amount leaves the
    /// quoted one, to the atom. A lamport an atom on both sides, so the fee
    /// on top buys as much buy token as it costs.
    #[test]
    fn an_after_fee_quote_takes_the_fee_the_driver_takes() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let side = selling(dto::SellAmount::AfterFee { value: 1_000 });
        for factor in [0.0007, 0.001, 0.5] {
            let policies = [protocol_fees::FeePolicy::Volume { factor }];
            for (buy_amount, rent) in [(1_000_000, 0), (7_777_777, 2_039_280), (3, 1), (1, 0)] {
                let route = quote(1_000, buy_amount, 0);
                let (quoted, costs) = net(
                    route.clone(),
                    dto::Kind::Sell,
                    rent,
                    lamport_an_atom,
                    Some(FeeFactor::new(factor)),
                )
                .unwrap();
                let (amounts, costs) = amounts(
                    &side,
                    &route,
                    &quoted,
                    costs,
                    Some(FeeFactor::new(factor)),
                    lamport_an_atom,
                    Solana::NATIVE_PRICE_DENOMINATOR,
                )
                .unwrap();
                // The fee is the rent alone.
                assert_eq!(amounts.fee_amount, rent);
                let signed_sell_amount = amounts.sell_amount + amounts.fee_amount;
                let mut fill = protocol_fees::Order::<Solana> {
                    uid: IntentHash([0; 32]),
                    sell_token: ChainPubkey([1; 32]),
                    buy_token: ChainPubkey([2; 32]),
                    sell_amount: signed_sell_amount,
                    buy_amount: amounts.buy_amount,
                    executed_sell: signed_sell_amount,
                    executed_buy: buy_amount,
                    side: protocol_fees::Side::Sell,
                };
                let fee = protocol_fees::apply_protocol_fees(&mut fill, &policies).unwrap();
                assert_eq!(
                    (fill.executed_buy, fee),
                    (amounts.buy_amount, costs.protocol_fee()),
                    "{factor} {buy_amount} {rent}"
                );
            }
        }
    }

    /// The fee is the execution cost alone and the volume fee is in the
    /// amounts, so the SDK recovers the volume fee from `protocolFeeBps` as
    /// it does on EVM: a sell order's off the buy amount, a buy order's off
    /// the sell amount plus the fee. Its formulas round on their own, so
    /// within an atom.
    #[test]
    fn the_sdk_recovers_the_volume_fee_from_the_amounts() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let route = quote(10_000_000, 7_777_777, 1_234);
        for factor in [0.0002, 0.001, 0.005] {
            let factor = FeeFactor::new(factor);
            // What the response sends as `protocolFeeBps`.
            let bps: u128 = factor.to_bps_str().parse().unwrap();
            let factor = Some(factor);
            for (side, kind) in [
                (
                    selling(dto::SellAmount::BeforeFee { value: 10_000_000 }),
                    dto::Kind::Sell,
                ),
                (
                    selling(dto::SellAmount::AfterFee { value: 10_000_000 }),
                    dto::Kind::Sell,
                ),
                (
                    dto::Side::Buy {
                        buy_amount_after_fee: 7_777_777,
                    },
                    dto::Kind::Buy,
                ),
            ] {
                let (quoted, costs) =
                    net(route.clone(), kind, 2_039_280, lamport_an_atom, factor).unwrap();
                let (amounts, costs) = amounts(
                    &side,
                    &route,
                    &quoted,
                    costs,
                    factor,
                    lamport_an_atom,
                    Solana::NATIVE_PRICE_DENOMINATOR,
                )
                .unwrap();
                assert_eq!(amounts.fee_amount, costs.execution_cost());
                let sdk_fee = match kind {
                    dto::Kind::Sell => u128::from(amounts.buy_amount) * bps / (10_000 - bps),
                    dto::Kind::Buy => {
                        u128::from(amounts.sell_amount + amounts.fee_amount) * bps / (10_000 + bps)
                    }
                };
                assert!(
                    sdk_fee.abs_diff(costs.protocol_fee().into()) <= 1,
                    "{side:?} {bps} {sdk_fee} {}",
                    costs.protocol_fee()
                );
            }
        }
    }

    fn best(
        quotes: Vec<quoter::Quote>,
        kind: dto::Kind,
        rent: u64,
        price: NonZero<u64>,
        prefer_verified: bool,
    ) -> Option<(quoter::Quote, Costs)> {
        rank(quotes, kind, rent, price, None, prefer_verified)
            .into_iter()
            .next()
            .and_then(|(_, netted)| netted)
    }

    fn legs(quote: &quoter::Quote) -> (u64, u64) {
        (quote.sell_amount, quote.buy_amount)
    }

    /// 600 lamports of rent and a 400 lamport fee are 2000 atoms of a token
    /// worth half a lamport an atom: off the buy leg of a sell order, onto
    /// the sell leg of a buy order. Nothing to take leaves the quote as the
    /// driver gave it.
    #[test]
    fn the_cost_comes_out_of_the_side_the_trader_does_not_fix() {
        let price = price(Solana::NATIVE_PRICE_DENOMINATOR / 2);
        let (sell, costs) =
            net(quote(1_000, 5_000, 400), dto::Kind::Sell, 600, price, None).unwrap();
        assert_eq!(legs(&sell), (1_000, 3_000));
        assert_eq!(costs, Costs::new(800, 1_200, 0).unwrap());
        assert_eq!(costs.total(), 2_000);
        let (buy, _) = net(quote(1_000, 5_000, 400), dto::Kind::Buy, 600, price, None).unwrap();
        assert_eq!(legs(&buy), (3_000, 5_000));
        let (free, _) = net(quote(1_000, 5_000, 0), dto::Kind::Sell, 0, price, None).unwrap();
        assert_eq!(legs(&free), (1_000, 5_000));
    }

    /// At three lamports an atom, one lamport is a third of an atom and
    /// costs a whole one, three lamports cost one, four cost two. The rent
    /// and the fee round up on their own, so a lamport of each costs two.
    #[test]
    fn the_cut_rounds_up_against_the_trader() {
        let price = price(3 * Solana::NATIVE_PRICE_DENOMINATOR);
        for (lamports, buy_amount) in [(1, 4_999), (3, 4_999), (4, 4_998)] {
            let (sell, _) = net(
                quote(1_000, 5_000, lamports),
                dto::Kind::Sell,
                0,
                price,
                None,
            )
            .unwrap();
            assert_eq!(sell.buy_amount, buy_amount);
            let (buy, _) = net(
                quote(1_000, 5_000, lamports),
                dto::Kind::Buy,
                0,
                price,
                None,
            )
            .unwrap();
            assert_eq!(buy.sell_amount, 1_000 + 5_000 - buy_amount);
        }
        let (sell, costs) = net(quote(1_000, 5_000, 1), dto::Kind::Sell, 1, price, None).unwrap();
        assert_eq!((sell.buy_amount, costs.total()), (4_998, 2));
    }

    /// A sell order delivering nothing after the cut, a buy order whose sell
    /// leg overflows, and a cut past `u64::MAX` are all dropped.
    #[test]
    fn a_quote_that_cannot_absorb_its_cost_is_dropped() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let sell = |buy_amount, fee| {
            net(
                quote(1_000, buy_amount, fee),
                dto::Kind::Sell,
                0,
                lamport_an_atom,
                None,
            )
        };
        assert!(sell(500, 500).is_none());
        assert_eq!(sell(501, 500).unwrap().0.buy_amount, 1);
        assert!(
            net(
                quote(u64::MAX, 500, 1),
                dto::Kind::Buy,
                0,
                lamport_an_atom,
                None
            )
            .is_none()
        );
        assert!(
            net(
                quote(1_000, 5_000, u64::MAX),
                dto::Kind::Sell,
                0,
                price(1),
                None
            )
            .is_none()
        );
    }

    /// Ten basis points off the leg the cost left: a sell order's buy leg,
    /// a buy order's sell leg once the cost is on it. A zero factor and no
    /// factor take nothing, and a sell leg can overflow with the fee on top.
    #[test]
    fn the_volume_fee_is_its_share_of_the_cut_leg() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let ten_bps = Some(FeeFactor::new(0.001));
        let (sell, costs) = net(
            quote(1_000, 1_000_000, 0),
            dto::Kind::Sell,
            0,
            lamport_an_atom,
            ten_bps,
        )
        .unwrap();
        assert_eq!(legs(&sell), (1_000, 999_000));
        assert_eq!(costs, Costs::new(0, 0, 1_000).unwrap());
        assert_eq!(costs.total(), 1_000);
        let (buy, costs) = net(
            quote(1_000_000, 5_000, 1_000),
            dto::Kind::Buy,
            0,
            lamport_an_atom,
            ten_bps,
        )
        .unwrap();
        assert_eq!(legs(&buy), (1_002_001, 5_000));
        assert_eq!((costs.protocol_fee(), costs.total()), (1_001, 2_001));
        for factor in [None, Some(FeeFactor::new(0.0))] {
            let (free, costs) = net(
                quote(1_000, 1_000_000, 0),
                dto::Kind::Sell,
                0,
                lamport_an_atom,
                factor,
            )
            .unwrap();
            assert_eq!(legs(&free), (1_000, 1_000_000));
            assert_eq!((costs.protocol_fee(), costs.total()), (0, 0));
        }
        assert!(
            net(
                quote(u64::MAX - 1, 5_000, 0),
                dto::Kind::Buy,
                0,
                lamport_an_atom,
                ten_bps,
            )
            .is_none()
        );
    }

    /// The fee comes off the leg the cost left, the leg the driver takes it
    /// from at settlement, computed as the driver computes it, so the quote
    /// promises what the driver delivers for the same route.
    #[test]
    fn the_quote_takes_the_fee_the_driver_takes() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let factor = FeeFactor::new(0.0007);
        let policies = [protocol_fees::FeePolicy::Volume {
            factor: factor.get(),
        }];
        for (kind, side) in [
            (dto::Kind::Sell, protocol_fees::Side::Sell),
            (dto::Kind::Buy, protocol_fees::Side::Buy),
        ] {
            for (sell_amount, buy_amount, network_fee, rent) in [
                (1_000, 1_000_000, 0, 0),
                (333_333, 7_777_777, 1_234, 2_039_280),
                (7, 3, 1, 0),
            ] {
                let (quoted, costs) = net(
                    quote(sell_amount, buy_amount, network_fee),
                    kind,
                    rent,
                    lamport_an_atom,
                    Some(factor),
                )
                .unwrap();
                // The fill as the driver's cut leaves it, before the fee.
                let cut = costs.execution_cost();
                let (executed_sell, executed_buy) = match kind {
                    dto::Kind::Sell => (sell_amount, buy_amount - cut),
                    dto::Kind::Buy => (sell_amount + cut, buy_amount),
                };
                let mut fill = protocol_fees::Order::<Solana> {
                    uid: IntentHash([0; 32]),
                    sell_token: ChainPubkey([1; 32]),
                    buy_token: ChainPubkey([2; 32]),
                    sell_amount: executed_sell,
                    buy_amount: executed_buy,
                    executed_sell,
                    executed_buy,
                    side,
                };
                let fee = protocol_fees::apply_protocol_fees(&mut fill, &policies).unwrap();
                assert_eq!(
                    (fill.executed_sell, fill.executed_buy, fee),
                    (quoted.sell_amount, quoted.buy_amount, costs.protocol_fee()),
                    "{kind:?} {sell_amount} {buy_amount} {network_fee} {rent}"
                );
            }
        }
    }

    /// The raw-best quote loses to the one whose own network fee leaves the
    /// trader more, and a quote that cannot absorb its cost never wins.
    #[test]
    fn the_best_quote_is_the_best_netted_one() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let quotes = vec![
            quote(1_000, 5_000, 0),
            quote(1_000, 5_100, 200),
            quote(1_000, 10, 0),
        ];
        let (sell, _) = best(quotes, dto::Kind::Sell, 50, lamport_an_atom, false).unwrap();
        assert_eq!((sell.buy_amount, sell.network_fee), (4_950, 0));
        let quotes = vec![quote(1_000, 5_000, 0), quote(900, 5_000, 200)];
        let (buy, _) = best(quotes, dto::Kind::Buy, 50, lamport_an_atom, false).unwrap();
        assert_eq!((buy.sell_amount, buy.network_fee), (1_050, 0));
        assert!(
            best(
                vec![quote(1_000, 10, 0)],
                dto::Kind::Sell,
                50,
                lamport_an_atom,
                false
            )
            .is_none()
        );
    }

    /// Preferring verified quotes, a verified quote beats a better unverified
    /// one on either side, the best verified quote wins among verified ones,
    /// and a verified quote that cannot absorb its cost fails the quote. Not
    /// preferring them, the amounts alone rank.
    #[test]
    fn a_verified_quote_outranks_a_better_unverified_one_when_preferred() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let verified = |sell_amount, buy_amount| quoter::Quote {
            verified: true,
            ..quote(sell_amount, buy_amount, 0)
        };
        let sells = || {
            vec![
                quote(1_000, 5_000, 0),
                verified(1_000, 4_000),
                verified(1_000, 4_500),
            ]
        };
        let (sell, _) = best(sells(), dto::Kind::Sell, 0, lamport_an_atom, true).unwrap();
        assert_eq!((sell.buy_amount, sell.verified), (4_500, true));
        let (sell, _) = best(sells(), dto::Kind::Sell, 0, lamport_an_atom, false).unwrap();
        assert_eq!((sell.buy_amount, sell.verified), (5_000, false));
        let buys = || {
            vec![
                quote(1_000, 5_000, 0),
                verified(1_200, 5_000),
                verified(1_100, 5_000),
            ]
        };
        let (buy, _) = best(buys(), dto::Kind::Buy, 0, lamport_an_atom, true).unwrap();
        assert_eq!((buy.sell_amount, buy.verified), (1_100, true));
        let (buy, _) = best(buys(), dto::Kind::Buy, 0, lamport_an_atom, false).unwrap();
        assert_eq!((buy.sell_amount, buy.verified), (1_000, false));
        let uncovered = || vec![quote(1_000, 5_000, 0), verified(1_000, 10)];
        assert!(best(uncovered(), dto::Kind::Sell, 50, lamport_an_atom, true).is_none());
        let (sell, _) = best(uncovered(), dto::Kind::Sell, 50, lamport_an_atom, false).unwrap();
        assert_eq!((sell.buy_amount, sell.verified), (4_950, false));
    }

    #[test]
    fn the_competition_keeps_every_quote_best_first() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let named = |driver: &str, buy_amount, fee| quoter::Quote {
            driver: driver.to_owned(),
            ..quote(1_000, buy_amount, fee)
        };
        let ranked = rank(
            vec![
                named("raw-best", 5_100, 200),
                named("dropped", 10, 0),
                named("best", 5_000, 0),
            ],
            dto::Kind::Sell,
            50,
            lamport_an_atom,
            None,
            false,
        );
        let order = ranked
            .iter()
            .map(|(quote, netted)| (&*quote.driver, netted.as_ref().map(|(q, _)| q.buy_amount)))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                ("best", Some(4_950)),
                ("raw-best", Some(4_850)),
                ("dropped", None)
            ]
        );
    }

    /// Which driver wins is observable, so the tie-break is pinned.
    #[test]
    fn a_tie_goes_to_the_first_driver() {
        let lamport_an_atom = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let named = |driver: &str| quoter::Quote {
            driver: driver.to_owned(),
            ..quote(1_000, 5_000, 0)
        };
        let winner = |kind| {
            rank(
                vec![named("first"), named("second")],
                kind,
                50,
                lamport_an_atom,
                None,
                false,
            )
            .swap_remove(0)
            .0
            .driver
        };
        assert_eq!(winner(dto::Kind::Sell), "first");
        assert_eq!(winner(dto::Kind::Buy), "first");
    }

    /// Base58 pubkeys and amounts as strings, like the API.
    #[test]
    fn the_competition_serializes_for_the_log_line() {
        let price = price(Solana::NATIVE_PRICE_DENOMINATOR);
        let ranked = rank(
            vec![quote(1_000, 5_000, 400), quote(1_000, 10, 0)],
            dto::Kind::Sell,
            100,
            price,
            None,
            false,
        );
        let request = request(Pubkey::new_unique(), Pubkey::new_unique(), None);
        let expiration = Utc::now();
        let metadata = CompetitionMetadata {
            quote_id: None,
            sell_token_price: 7,
            buy_token_price: Solana::NATIVE_PRICE_DENOMINATOR,
            buy_token_ata_rent: 100,
            volume_fee_factor: None,
            expiration,
        };
        let json = serde_json::to_value(competition(
            &request,
            dto::Kind::Sell,
            1_000,
            metadata,
            &ranked,
        ))
        .unwrap();
        assert_eq!(json["request"]["from"], request.from.to_string());
        assert_eq!(json["request"]["kind"], "sell");
        assert_eq!(json["request"]["amount"], "1000");
        assert_eq!(json["request"]["sellToken"], request.sell_token.to_string());
        assert_eq!(json["metadata"]["buyTokenAtaRent"], "100");
        assert_eq!(json["metadata"]["sellTokenPrice"], "7");
        assert_eq!(
            json["metadata"]["buyTokenPrice"],
            Solana::NATIVE_PRICE_DENOMINATOR.to_string()
        );
        assert_eq!(
            json["metadata"]["expiration"],
            serde_json::to_value(expiration).unwrap()
        );
        // Filled in once the winner is stored.
        assert!(json["metadata"]["quoteId"].is_null());
        assert!(json["metadata"]["volumeFeeFactor"].is_null());
        let winner = &json["quotes"][0];
        assert_eq!(winner["driver"], "driver");
        assert_eq!(winner["solver"], Pubkey::default().to_string());
        assert_eq!(winner["buyAmount"], "4500");
        assert_eq!(winner["quotedBuyAmount"], "5000");
        assert_eq!(winner["networkFee"], "400");
        assert_eq!(winner["verified"], false);
        assert_eq!(winner["elapsedMs"], 1);
        let dropped = &json["quotes"][1];
        assert!(dropped["sellAmount"].is_null());
        assert!(dropped["buyAmount"].is_null());
    }

    #[test]
    fn a_recipient_receives_at_any_token_account_of_the_mint() {
        let (mint, owner) = (Pubkey::new_unique(), Pubkey::new_unique());
        let ata = associated_token_account(&owner, &mint, TokenProgram::SplToken);
        let auxiliary = Pubkey::new_unique();
        let receives = |recipient, account: &Account| {
            recipient_receives(recipient, account, &mint)
                .map_err(|(_, body)| body.description.clone())
        };
        assert_eq!(
            receives(owner, &system_account(1_000_000_000, 0)),
            Ok(false)
        );
        let pda = Account {
            owner: Pubkey::new_unique(),
            ..system_account(1_000_000_000, 0)
        };
        assert_eq!(receives(owner, &pda), Ok(false));
        let initialized = token_account(&mint, &owner, AccountState::Initialized);
        assert_eq!(receives(ata, &initialized), Ok(true));
        assert_eq!(receives(auxiliary, &initialized), Ok(true));
        let cannot_receive = Err(format!(
            "the buy token account {ata} cannot receive the payout"
        ));
        assert_eq!(
            receives(ata, &token_account(&mint, &owner, AccountState::Frozen)),
            cannot_receive
        );
        assert_eq!(
            receives(
                ata,
                &token_account(&Pubkey::new_unique(), &owner, AccountState::Initialized)
            ),
            cannot_receive
        );
    }

    #[test]
    fn the_read_prices_the_account_by_its_mint_at_the_rent_sysvar() {
        let mint = Pubkey::new_unique();
        let rent = rent_account();
        let read =
            |entries: Vec<(Pubkey, Account)>| read_ata_rent(&entries.into_iter().collect(), &mint);
        assert_eq!(
            read(vec![
                (mint, classic_mint(6)),
                (sysvar::rent::ID, rent.clone())
            ]),
            1_488_440
        );
        assert_eq!(
            read(vec![
                (mint, token_2022_mint(&[], |_| {})),
                (sysvar::rent::ID, rent.clone()),
            ]),
            1_513_840
        );
        assert_eq!(read(vec![(mint, classic_mint(6))]), 2_039_280);
        assert_eq!(
            read(vec![(sysvar::rent::ID, rent)]),
            max_ata_rent(&mainnet_rent())
        );
    }

    #[test]
    fn the_associated_token_account_address_owes_what_it_lacks() {
        let (mint, owner) = (Pubkey::new_unique(), Pubkey::new_unique());
        let ata = associated_token_account(&owner, &mint, TokenProgram::SplToken);
        let owed = |account: &Account| {
            ata_rent_owed(ata, account, &mint, 1_488_440).map_err(|(status, _)| status)
        };
        assert_eq!(
            owed(&token_account(&mint, &owner, AccountState::Initialized)),
            Ok(0)
        );
        assert_eq!(owed(&system_account(1_000_000, 0)), Ok(488_440));
        assert_eq!(owed(&system_account(2_000_000, 0)), Ok(0));
        assert_eq!(
            owed(&system_account(1_000_000, 8)),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            owed(&token_account(&mint, &owner, AccountState::Frozen)),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            owed(&token_account(
                &Pubkey::new_unique(),
                &owner,
                AccountState::Initialized
            )),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    /// The account read answers the recipient, its associated token account,
    /// the buy mint, then the rent sysvar.
    #[tokio::test]
    async fn a_missing_buy_token_account_owes_its_rent() {
        let (owner, mint, receiver) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let wallet = account_json(&Account {
            lamports: 1_000_000_000,
            owner: solana_system_interface::program::ID,
            ..Default::default()
        });
        let pre_funded = account_json(&Account {
            lamports: 1_000_000,
            owner: solana_system_interface::program::ID,
            ..Default::default()
        });
        let token_account = token_account_json(&mint, &owner);
        let classic = account_json(&classic_mint(6));
        let token_2022 = account_json(&token_2022_mint(&[], |_| {}));
        let rent = account_json(&rent_account());
        let null = serde_json::Value::Null;
        for (receiver, accounts, program, cost) in [
            (
                None,
                [wallet.clone(), token_account.clone(), classic.clone()],
                TokenProgram::SplToken,
                0,
            ),
            (
                None,
                [wallet.clone(), null.clone(), classic.clone()],
                TokenProgram::SplToken,
                1_488_440,
            ),
            (
                None,
                [wallet.clone(), null.clone(), token_2022.clone()],
                TokenProgram::Token2022,
                1_513_840,
            ),
            (
                None,
                [wallet.clone(), pre_funded.clone(), classic.clone()],
                TokenProgram::SplToken,
                488_440,
            ),
            (
                None,
                [wallet.clone(), wallet.clone(), classic.clone()],
                TokenProgram::SplToken,
                0,
            ),
            (
                None,
                [wallet.clone(), null.clone(), null.clone()],
                TokenProgram::SplToken,
                max_ata_rent(&mainnet_rent()),
            ),
            (
                Some(receiver),
                [
                    token_account_json(&mint, &Pubkey::new_unique()),
                    null.clone(),
                    classic.clone(),
                ],
                TokenProgram::SplToken,
                0,
            ),
            (
                Some(receiver),
                [wallet.clone(), token_account.clone(), classic.clone()],
                TokenProgram::SplToken,
                0,
            ),
            (
                Some(receiver),
                [wallet.clone(), null.clone(), classic.clone()],
                TokenProgram::SplToken,
                1_488_440,
            ),
            (
                Some(receiver),
                [null.clone(), null.clone(), classic.clone()],
                TokenProgram::SplToken,
                1_488_440,
            ),
        ] {
            let sponsoring = sponsoring(multiple_accounts_json(
                accounts.iter().cloned().chain([rent.clone()]),
            ));
            assert_eq!(
                buy_account_rent(
                    Some(&sponsoring),
                    &request(owner, mint, receiver),
                    BuyProgram::Known(program)
                )
                .await
                .unwrap(),
                cost,
                "{receiver:?} {accounts:?} {program:?}"
            );
        }
        let without_rent_sysvar = sponsoring(multiple_accounts_json([wallet, null, classic]));
        assert_eq!(
            buy_account_rent(
                Some(&without_rent_sysvar),
                &request(owner, mint, None),
                BuyProgram::Known(TokenProgram::SplToken)
            )
            .await
            .unwrap(),
            2_039_280
        );
    }

    #[tokio::test]
    async fn an_unreceivable_buy_token_account_is_refused() {
        let (owner, mint, receiver) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let wallet = account_json(&Account {
            lamports: 1_000_000_000,
            owner: solana_system_interface::program::ID,
            ..Default::default()
        });
        let frozen = frozen_token_account_json(&mint, &owner);
        let other_mint_account = token_account_json(&Pubkey::new_unique(), &owner);
        let system_account_with_data = account_json(&Account {
            lamports: 1_000_000_000,
            owner: solana_system_interface::program::ID,
            data: vec![0; 8],
            ..Default::default()
        });
        let classic = account_json(&classic_mint(6));
        let null = serde_json::Value::Null;
        for (receiver, accounts) in [
            (None, [wallet.clone(), frozen.clone(), classic.clone()]),
            (
                None,
                [wallet.clone(), other_mint_account.clone(), classic.clone()],
            ),
            (
                None,
                [wallet.clone(), system_account_with_data, classic.clone()],
            ),
            (Some(receiver), [frozen, null.clone(), classic.clone()]),
            (Some(receiver), [other_mint_account, null, classic]),
        ] {
            let sponsoring = sponsoring(multiple_accounts_json(accounts.clone()));
            let (status, body) = buy_account_rent(
                Some(&sponsoring),
                &request(owner, mint, receiver),
                BuyProgram::Known(TokenProgram::SplToken),
            )
            .await
            .unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{receiver:?} {accounts:?}");
            assert_eq!(body.error_type, "InvalidBuyTokenAccount");
        }
    }

    #[test]
    fn the_buy_token_account_is_the_recipient_or_its_associated_token_account() {
        let (from, mint, receiver) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        assert_eq!(
            buy_token_account_candidates(
                &request(from, mint, Some(receiver)),
                TokenProgram::Token2022
            ),
            [
                receiver,
                get_associated_token_address_with_program_id(
                    &receiver,
                    &mint,
                    &spl_token_2022_interface::ID
                ),
            ]
        );
        assert_eq!(
            buy_token_account_candidates(&request(from, mint, None), TokenProgram::SplToken),
            [
                from,
                get_associated_token_address_with_program_id(
                    &from,
                    &mint,
                    &spl_token_interface::ID
                ),
            ]
        );
    }

    /// The account read answers the buy mint, then the rent sysvar: an
    /// anonymous quote has no recipient to read.
    #[tokio::test]
    async fn an_anonymous_quote_owes_the_rent_of_a_missing_account() {
        let request = request(Pubkey::default(), Pubkey::new_unique(), None);
        let sponsoring = sponsoring(multiple_accounts_json([
            account_json(&classic_mint(6)),
            account_json(&rent_account()),
        ]));
        assert_eq!(
            buy_account_rent(
                Some(&sponsoring),
                &request,
                BuyProgram::Known(TokenProgram::SplToken)
            )
            .await
            .unwrap(),
            1_488_440
        );
    }

    #[tokio::test]
    async fn native_buys_owe_no_rent() {
        let owner = Pubkey::new_unique();
        for request in [
            request(owner, ENCODED_NATIVE_SOL_TRANSFER, None),
            request(
                owner,
                ENCODED_NATIVE_SOL_TRANSFER,
                Some(Pubkey::new_unique()),
            ),
        ] {
            assert_eq!(
                buy_account_rent(None, &request, BuyProgram::new(&request, None))
                    .await
                    .unwrap(),
                0,
                "{request:?}"
            );
        }
    }

    /// A receiver that is a token account pays the wallet that owns it. Any
    /// other receiver is the wallet. Nothing is read for a native SOL buy,
    /// without a receiver or without sponsoring, and a failed read tells no
    /// wallet.
    #[tokio::test]
    async fn a_receiver_token_account_pays_out_to_its_wallet() {
        let (from, mint, receiver, wallet) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let token_account =
            sponsoring(multiple_accounts_json([token_account_json(&mint, &wallet)]));
        let missing = sponsoring(multiple_accounts_json([serde_json::Value::Null]));
        let failing = sponsoring(serde_json::json!("not an account list"));
        let native = ENCODED_NATIVE_SOL_TRANSFER;
        for (sponsoring, buy_token, named, expected) in [
            (Some(&token_account), mint, Some(receiver), Some(wallet)),
            (Some(&missing), mint, Some(receiver), Some(receiver)),
            (Some(&token_account), native, Some(receiver), None),
            (Some(&token_account), mint, None, None),
            (None, mint, Some(receiver), None),
            (Some(&failing), mint, Some(receiver), None),
        ] {
            assert_eq!(
                receiver_payout_wallet(sponsoring, &request(from, buy_token, named)).await,
                expected,
                "{buy_token} {named:?}"
            );
        }
    }

    /// Even an SPL Token mint is priced at the Token-2022 ceiling unread,
    /// with or without a recipient.
    #[tokio::test]
    async fn an_unread_buy_token_account_owes_the_largest_rent() {
        let largest = max_ata_rent(&Rent::default());
        let anonymous = request(Pubkey::default(), Pubkey::new_unique(), None);
        assert_eq!(
            buy_account_rent(None, &anonymous, BuyProgram::Unread)
                .await
                .unwrap(),
            largest
        );
        let request = request(Pubkey::new_unique(), Pubkey::new_unique(), None);
        let exists = sponsoring(multiple_accounts_json([
            serde_json::Value::Null,
            token_account_json(&request.buy_token, &request.from),
            account_json(&classic_mint(6)),
            account_json(&rent_account()),
        ]));
        let failing = sponsoring(serde_json::json!("not an account list"));
        for (sponsoring, program) in [
            (None, BuyProgram::Known(TokenProgram::SplToken)),
            (Some(&exists), BuyProgram::Unread),
            (Some(&failing), BuyProgram::Known(TokenProgram::SplToken)),
        ] {
            assert_eq!(
                buy_account_rent(sponsoring, &request, program)
                    .await
                    .unwrap(),
                largest
            );
        }
    }

    #[test]
    fn native_sol_buys_count_as_wsol() {
        let mint = Pubkey::new_unique();
        assert!(same_token(&mint, &mint));
        assert!(!same_token(&mint, &Pubkey::new_unique()));
        assert!(same_token(&native_mint::ID, &ENCODED_NATIVE_SOL_TRANSFER));
        assert!(!same_token(&mint, &ENCODED_NATIVE_SOL_TRANSFER));
        // As a sell token the System Program ID is not SOL. A SOL sell names
        // the wSOL mint.
        assert!(!same_token(&ENCODED_NATIVE_SOL_TRANSFER, &native_mint::ID));
    }

    /// Only a token the autopilot cannot price is [`Error::NoLiquidity`]. A
    /// rate-limited lookup gets the same reply as another error.
    #[test]
    fn only_an_unpriced_token_is_no_liquidity() {
        let token = Pubkey::new_unique();
        let unpriced = price_error(token, prices::Error::NoLiquidity);
        assert!(matches!(unpriced, Error::NoLiquidity(_)));
        let limited = price_error(token, prices::Error::RateLimited);
        assert!(matches!(limited, Error::Reply(_)));
        for err in [unpriced, limited] {
            let (status, body) = error::Reply::from(err);
            assert_eq!(
                (status, body.error_type),
                (StatusCode::NOT_FOUND, "NoLiquidity")
            );
        }
    }
}
