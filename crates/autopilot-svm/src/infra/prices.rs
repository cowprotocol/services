//! Native token prices for auction tokens, denominated in wSOL.

use {
    crate::infra::config,
    anyhow::{Context, Result, anyhow},
    chain_types::{
        ChainTypes,
        solana::{NATIVE_SOL, Solana},
    },
    cow_solana_rpc::SolanaRPC,
    futures::{
        FutureExt,
        StreamExt,
        stream::{self, FuturesUnordered},
    },
    moka::sync::Cache,
    request_sharing::{BoxRequestSharing, RequestSharing},
    serde::{Deserialize, Serialize},
    serde_with::{DisplayFromStr, serde_as},
    solana_sdk::pubkey::Pubkey,
    spl_token_2022_interface::{
        extension::{
            BaseStateWithExtensions,
            StateWithExtensions,
            scaled_ui_amount::ScaledUiAmountConfig,
        },
        state::Mint,
    },
    std::{
        collections::{HashMap, HashSet},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    },
    url::Url,
};

/// CoinGecko's authorization header for Pro plans.
const API_KEY_HEADER: &str = "x-cg-pro-api-key";

/// Ceiling on one request to a price source, so a hung endpoint cannot stall
/// the auction cut.
const SOURCE_TIMEOUT: Duration = Duration::from_secs(3);

/// Time reserved out of a driver probe's timeout for the driver to finish
/// its answer and for the response to travel back. The driver spends
/// everything up to the deadline it is given, so without a reserve a
/// near-deadline answer races the probe's own timeout.
const RESPONSE_RESERVE: Duration = Duration::from_millis(500);

/// Driver quotes in flight at once, bounding the load one lookup puts on a
/// single driver.
const DRIVER_CONCURRENCY: usize = 10;

/// Mints per `getMultipleAccounts` request, the RPC method's cap.
const ACCOUNTS_CHUNK: usize = 100;

/// Mints per CoinGecko request, the most `simple/token_price` prices in one
/// answer. The denominator needs no slot: wSOL prices at the denominator
/// without being asked.
const PRICES_CHUNK: usize = 20;

/// Cap on entries per cache. Past it the least used are evicted, so memory
/// stays bounded however many distinct mints the auctions see.
const MAX_CACHE_SIZE: u64 = 20_000;

/// How long a scaled UI amount mint stays cached: its issuer can replace the
/// multiplier schedule, and a stale schedule misprices every atom of the mint
/// by the change. Decimals never change, so every other mint stays until
/// evicted.
const MINT_TTL: Duration = Duration::from_secs(60);

/// A cache capped at [`MAX_CACHE_SIZE`] entries.
fn bounded<V: Clone + Send + Sync + 'static>() -> Cache<Pubkey, V> {
    Cache::builder().max_capacity(MAX_CACHE_SIZE).build()
}

/// A price source answered 429. A lookup where every source failed and one
/// was rate limited fails with this and caches nothing, so the next lookup
/// asks again instead of serving its tokens as unpriced.
#[derive(Debug, thiserror::Error)]
#[error("rate limited by the price source")]
pub struct RateLimited;

/// CoinGecko answered with a price older than the configured age, or without
/// an update time. The token counts as unpriced by CoinGecko.
#[derive(Debug, thiserror::Error)]
#[error("stale price, last updated at {last_updated_at:?}")]
struct StalePrice {
    /// Unix time the price last changed.
    last_updated_at: Option<i64>,
}

/// Native price lookups for auction tokens, cached per token. The sources
/// are asked by stage until a token has the required number of prices, and
/// the best of them wins. A background task keeps the tokens of the latest
/// lookup fresh, so a cut normally reads the cache instead of waiting on a
/// source. Without sources every token prices at the native denominator.
#[derive(Clone)]
pub enum NativePrices {
    /// No sources configured: every token prices at the native denominator
    /// and nothing is fetched.
    Denominated,
    Configured(Arc<Inner>),
}

pub struct Inner {
    stages: Vec<Vec<Source>>,
    /// Prices a token needs before its lookup stops asking.
    results_required: usize,
    rpc: SolanaRPC,
    wrapped_native: Pubkey,
    ttl: Duration,
    /// Fetched prices by mint. `None` records a mint no estimator prices, so
    /// unpriced mints are not refetched every cut.
    prices: Cache<Pubkey, (Instant, Option<u64>)>,
    /// Read mints by read time. A scaled UI amount mint expires after
    /// [`MINT_TTL`], the rest stay until evicted.
    mints: Cache<Pubkey, (Instant, MintInfo)>,
    /// The tokens of the latest lookup, the set the refresher keeps fresh.
    maintained: Mutex<HashSet<Pubkey>>,
    /// Single-token lookups in flight, so a burst of quotes on one uncached
    /// token spends one source request instead of one each.
    single_lookups: BoxRequestSharing<Pubkey, Result<Option<u64>, Arc<anyhow::Error>>>,
}

/// What pricing reads from a mint account.
#[derive(Clone, Copy)]
struct MintInfo {
    decimals: u8,
    /// The multiplier schedule of a mint with the scaled UI amount extension.
    /// Such a mint displays one whole token as its multiplier's worth of
    /// tokens.
    scaled_ui_amount: Option<ScaledUiAmountConfig>,
}

/// One configured price source.
enum Source {
    CoinGecko {
        client: reqwest::Client,
        endpoint: Url,
        api_key: Option<String>,
        /// Age past which a price is stale.
        max_price_age: Duration,
    },
    /// A solver driver quoted through its regular `/quote` route.
    Driver {
        client: reqwest::Client,
        name: String,
        endpoint: Url,
        /// Lamports sold per probe quote.
        probe_amount: u64,
        /// Timeout of one probe quote.
        probe_timeout: Duration,
    },
}

/// One priced entry of the CoinGecko `simple/token_price` response.
#[derive(Debug, Deserialize)]
struct Entry {
    sol: Option<f64>,
    /// Unix time the price last changed.
    last_updated_at: Option<i64>,
}

impl Entry {
    /// Whether the price changed within `max_age` of `now`. A price without
    /// an update time cannot be shown fresh.
    fn is_fresh(&self, now: i64, max_age: Duration) -> bool {
        let max_age = i64::try_from(max_age.as_secs()).unwrap_or(i64::MAX);
        self.last_updated_at
            .is_some_and(|updated| now.saturating_sub(updated) <= max_age)
    }
}

/// The driver `/quote` request: sell the probe amount of wSOL for the token.
#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct QuoteRequest {
    #[serde_as(as = "DisplayFromStr")]
    sell_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    buy_token: Pubkey,
    #[serde_as(as = "DisplayFromStr")]
    amount: u64,
    kind: &'static str,
    deadline: chrono::DateTime<chrono::Utc>,
}

/// The driver `/quote` response fields the price needs.
#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuoteResponse {
    #[serde_as(as = "DisplayFromStr")]
    sell_amount: u64,
    #[serde_as(as = "DisplayFromStr")]
    buy_amount: u64,
}

/// The kind of a driver error reply.
#[derive(Debug, Deserialize)]
struct ErrorBody {
    kind: String,
}

impl NativePrices {
    /// Builds the lookup and spawns its refresher. Must run inside a tokio
    /// runtime. Without configured sources the lookup prices every token at
    /// the denominator instead.
    pub fn new(config: &config::NativePrices, rpc: SolanaRPC, wrapped_native: Pubkey) -> Self {
        if config.estimators.iter().all(Vec::is_empty) {
            tracing::warn!(
                "no native price sources configured, pricing every token at the denominator"
            );
            return Self::Denominated;
        }
        let client = reqwest::Client::builder()
            .timeout(SOURCE_TIMEOUT)
            .build()
            .expect("reqwest client");
        let source = |estimator: &config::NativePriceEstimator| match estimator {
            config::NativePriceEstimator::CoinGecko => Source::CoinGecko {
                client: client.clone(),
                endpoint: config.coin_gecko.url.clone(),
                api_key: Some(config.coin_gecko.api_key.clone().into_inner())
                    .filter(|key| !key.is_empty()),
                max_price_age: config.coin_gecko.max_price_age,
            },
            config::NativePriceEstimator::Driver { name, url } => Source::Driver {
                client: client.clone(),
                name: name.clone(),
                endpoint: url.clone(),
                probe_amount: config.driver_probe_lamports,
                probe_timeout: config.driver_probe_timeout,
            },
        };
        let stages = config
            .estimators
            .iter()
            .filter(|stage| !stage.is_empty())
            .map(|stage| stage.iter().map(source).collect())
            .collect();
        let inner = Arc::new(Inner {
            stages,
            results_required: config.results_required.get(),
            rpc,
            wrapped_native,
            ttl: config.ttl,
            prices: bounded(),
            mints: bounded(),
            maintained: Mutex::new(HashSet::new()),
            single_lookups: RequestSharing::labelled("native_price".to_owned()),
        });
        let refresher = Arc::clone(&inner);
        tokio::spawn(async move {
            // Ticking well inside the refresh margin keeps an entry from
            // expiring between two passes.
            let tick = (refresher.ttl / 6).max(Duration::from_millis(50));
            loop {
                tokio::time::sleep(tick).await;
                refresher.refresh().await;
            }
        });
        Self::Configured(inner)
    }

    /// The lamport value of one atom of each token, scaled by 10^9 like
    /// [`ChainTypes::NATIVE_PRICE_DENOMINATOR`]. A token no estimator prices,
    /// or whose mint does not read, is absent from the result: solutions
    /// trading it score nothing. The call only fails when every estimator
    /// failed: a partially priced auction is normal, a wholly unpriced one on
    /// broken sources is not worth ranking.
    pub async fn prices(&self, tokens: HashSet<Pubkey>) -> Result<HashMap<Pubkey, u64>> {
        match self {
            Self::Denominated => Ok(tokens
                .into_iter()
                .map(|token| (token, Solana::NATIVE_PRICE_DENOMINATOR))
                .collect()),
            Self::Configured(inner) => {
                inner.maintain(&tokens);
                inner.lookup(tokens).await
            }
        }
    }

    /// The price of one token, see [`Self::prices`]. `None` for a token no
    /// estimator prices. Concurrent lookups of one token share one fetch, a
    /// waiter that stops waiting does not cancel it, and the refresher keeps
    /// maintaining the latest cut's tokens, not this one.
    pub async fn price(&self, token: Pubkey) -> Result<Option<u64>, Arc<anyhow::Error>> {
        match self {
            Self::Denominated => Ok(Some(Solana::NATIVE_PRICE_DENOMINATOR)),
            Self::Configured(inner) => {
                let fetcher = Arc::clone(inner);
                inner
                    .single_lookups
                    .shared_or_else(token, move |&token| {
                        // Spawned so a waiter's budget running out cannot
                        // cancel the fetch: a cancelled lookup caches nothing,
                        // and every later quote on the token would pay the
                        // same source round trips again.
                        tokio::spawn(async move {
                            fetcher
                                .lookup(HashSet::from([token]))
                                .await
                                .map(|mut prices| prices.remove(&token))
                                .map_err(Arc::new)
                        })
                        .map(|joined| joined.expect("native price lookup panicked"))
                        .boxed()
                    })
                    .await
            }
        }
    }

    /// A lookup pre-seeded for tests: the given verdicts never expire, nothing
    /// is fetched, and no refresher runs. `None` seeds a token no estimator
    /// prices.
    #[cfg(test)]
    pub(crate) fn seeded(entries: impl IntoIterator<Item = (Pubkey, Option<u64>)>) -> Self {
        let prices = bounded();
        for (token, price) in entries {
            prices.insert(token, (Instant::now(), price));
        }
        Self::Configured(Arc::new(Inner {
            stages: Vec::new(),
            results_required: 1,
            rpc: SolanaRPC::new_mock_with_mocks(Default::default()),
            wrapped_native: Pubkey::default(),
            ttl: Duration::from_secs(u64::MAX),
            prices,
            mints: bounded(),
            maintained: Mutex::new(HashSet::new()),
            single_lookups: RequestSharing::labelled("native_price".to_owned()),
        }))
    }
}

impl Inner {
    /// Whether `token` is SOL, wrapped or native: it prices at the
    /// denominator without a lookup.
    fn is_sol(&self, token: &Pubkey) -> bool {
        *token == self.wrapped_native || token.to_bytes() == NATIVE_SOL.0
    }

    /// One refresher pass: refetch the maintained tokens nearing expiry, so
    /// lookups keep hitting fresh entries. A failed pass only logs, the
    /// entries then expire and the next lookup fetches inline.
    async fn refresh(&self) {
        let margin = self.ttl / 3;
        let now = Instant::now();
        let expiring: Vec<Pubkey> = {
            let maintained = self.maintained.lock().expect("maintained set poisoned");
            maintained
                .iter()
                .filter(|token| {
                    self.prices
                        .get(*token)
                        .is_none_or(|(fetched, _)| now.duration_since(fetched) + margin >= self.ttl)
                })
                .copied()
                .collect()
        };
        metrics()
            .native_price_cache_size
            .set(i64::try_from(self.prices.entry_count()).unwrap_or(i64::MAX));
        if expiring.is_empty() {
            return;
        }
        if let Err(err) = self.fetch_into_cache(&expiring).await {
            tracing::warn!(?err, "native price refresh failed");
        }
        metrics()
            .native_price_cache_background_updates
            .inc_by(expiring.len() as u64);
    }

    fn maintain(&self, tokens: &HashSet<Pubkey>) {
        let mut maintained = self.maintained.lock().expect("maintained set poisoned");
        *maintained = tokens
            .iter()
            .filter(|token| !self.is_sol(token))
            .copied()
            .collect();
    }

    async fn lookup(&self, tokens: HashSet<Pubkey>) -> Result<HashMap<Pubkey, u64>> {
        let mut result = HashMap::new();
        let mut fetch = Vec::new();
        let mut hits = 0;
        let now = Instant::now();
        for token in &tokens {
            if self.is_sol(token) {
                result.insert(*token, Solana::NATIVE_PRICE_DENOMINATOR);
                continue;
            }
            match self.prices.get(token) {
                Some((fetched, price)) if now.duration_since(fetched) < self.ttl => {
                    hits += 1;
                    if let Some(price) = price {
                        result.insert(*token, price);
                    }
                }
                _ => fetch.push(*token),
            }
        }
        let access = &metrics().native_price_cache_access;
        access.with_label_values(&["hits"]).inc_by(hits);
        access
            .with_label_values(&["misses"])
            .inc_by(fetch.len() as u64);
        if fetch.is_empty() {
            return Ok(result);
        }

        self.fetch_into_cache(&fetch).await?;
        for token in fetch {
            if let Some((_, Some(price))) = self.prices.get(&token) {
                result.insert(token, price);
            }
        }
        Ok(result)
    }

    /// Ask the stages in turn for the tokens still short of the required
    /// prices, and cache every verdict.
    async fn fetch_into_cache(&self, tokens: &[Pubkey]) -> Result<()> {
        let now = Instant::now();
        let mints = self.mints(tokens, now).await?;
        // A token whose mint did not resolve cannot be scaled, so it counts
        // as unpriced until its entry expires.
        let (priceable, unpriceable): (Vec<_>, Vec<_>) = tokens
            .iter()
            .copied()
            .partition(|token| mints.contains_key(token));
        for token in unpriceable {
            self.prices.insert(token, (now, None));
        }
        if priceable.is_empty() {
            return Ok(());
        }

        // The best price of each token and how many sources priced it.
        let mut found: HashMap<Pubkey, (u64, usize)> = HashMap::new();
        // The source that quoted each token's best price.
        let mut winners: HashMap<Pubkey, &str> = HashMap::new();
        let priced = |found: &HashMap<Pubkey, (u64, usize)>, token: &Pubkey| {
            found.get(token).map_or(0, |(_, count)| *count)
        };
        let enough = |found: &HashMap<Pubkey, (u64, usize)>, token: &Pubkey| {
            priced(found, token) >= self.results_required
        };
        let mut failures = 0;
        let mut rate_limited = false;
        let mut next_stage = 0;
        while next_stage < self.stages.len() {
            let asked: Vec<Pubkey> = priceable
                .iter()
                .filter(|token| !enough(&found, token))
                .copied()
                .collect();
            if asked.is_empty() {
                break;
            }
            let missing = asked
                .iter()
                .map(|token| self.results_required - priced(&found, token))
                .max()
                .unwrap_or(0);
            // Stages are added while fewer sources are in flight than prices
            // are missing.
            let (asked, mints) = (&asked, &mints);
            let mut answers = FuturesUnordered::new();
            while next_stage < self.stages.len() && answers.len() < missing {
                answers.extend(self.stages[next_stage].iter().map(|source| async move {
                    (
                        source,
                        source.fetch(asked, mints, self.wrapped_native).await,
                    )
                }));
                next_stage += 1;
            }
            while let Some((source, answer)) = answers.next().await {
                match answer {
                    Ok(prices) => {
                        for (token, price) in prices {
                            // The best route sells the probe into the most
                            // atoms, so the lowest price wins.
                            let (best, count) = found.entry(token).or_insert((price, 0));
                            if *count == 0 || price < *best {
                                *best = price;
                                winners.insert(token, source.name());
                            }
                            *count += 1;
                        }
                    }
                    Err(err) => {
                        failures += 1;
                        rate_limited |= err.is::<RateLimited>();
                        tracing::warn!(source = source.name(), ?err, "price source failed");
                    }
                }
                // Dropping the sources still in flight cancels their requests.
                if asked.iter().all(|token| enough(&found, token)) {
                    break;
                }
            }
        }
        for source in winners.values() {
            metrics()
                .competition_price_estimator_queries_won
                .with_label_values(&[source, "buy"])
                .inc();
        }
        if failures > 0 && failures == self.stages.iter().map(Vec::len).sum::<usize>() {
            if rate_limited {
                return Err(RateLimited.into());
            }
            return Err(anyhow!("every native price source failed"));
        }
        for token in priceable {
            match found.get(&token) {
                Some((price, _)) => self.prices.insert(token, (now, Some(*price))),
                // A live price outlasts a pass where a source failed, so one
                // blip cannot wipe it before it expires.
                None if failures > 0
                    && self.prices.get(&token).is_some_and(|(fetched, price)| {
                        price.is_some() && now.duration_since(fetched) < self.ttl
                    }) => {}
                // Any other token no source priced is cached as unpriced,
                // even when a source failed, so cuts read the verdict
                // instead of waiting on the sources again. The refresher
                // keeps asking them in the background.
                None => self.prices.insert(token, (now, None)),
            }
        }
        Ok(())
    }

    /// The [`MintInfo`] per mint, from the cache or the mint accounts on
    /// chain. A mint that is missing or does not unpack as a mint of either
    /// token program is absent from the result: one odd token must not fail
    /// the price lookup and with it every auction cut.
    async fn mints(&self, tokens: &[Pubkey], now: Instant) -> Result<HashMap<Pubkey, MintInfo>> {
        let mut result = HashMap::new();
        let mut fetch = Vec::new();
        for token in tokens {
            match self.mints.get(token) {
                Some((read, mint))
                    if mint.scaled_ui_amount.is_none() || now.duration_since(read) < MINT_TTL =>
                {
                    result.insert(*token, mint);
                }
                _ => fetch.push(*token),
            }
        }
        if fetch.is_empty() {
            return Ok(result);
        }
        let mut accounts = HashMap::new();
        for chunk in fetch.chunks(ACCOUNTS_CHUNK) {
            accounts.extend(
                self.rpc
                    .multiple_accounts(chunk.iter().copied())
                    .await
                    .context("fetch mint accounts")?,
            );
        }
        for token in fetch {
            let Some(account) = accounts.get(&token) else {
                tracing::warn!(%token, "mint account not found, token unpriced");
                continue;
            };
            match StateWithExtensions::<Mint>::unpack(&account.data) {
                Ok(mint) => {
                    let info = MintInfo {
                        decimals: mint.base.decimals,
                        scaled_ui_amount: mint
                            .get_extension::<ScaledUiAmountConfig>()
                            .ok()
                            .copied(),
                    };
                    self.mints.insert(token, (now, info));
                    result.insert(token, info);
                }
                Err(err) => {
                    tracing::warn!(%token, ?err, "mint does not unpack, token unpriced");
                }
            }
        }
        Ok(result)
    }
}

impl Source {
    fn name(&self) -> &str {
        match self {
            Self::CoinGecko { .. } => "CoinGecko",
            Self::Driver { name, .. } => name,
        }
    }

    /// The scaled prices of the tokens this source can price, recording one
    /// `price_estimates` result and duration per token. Tokens it cannot
    /// price are absent, a transport or protocol failure fails the whole
    /// source.
    async fn fetch(
        &self,
        tokens: &[Pubkey],
        mints: &HashMap<Pubkey, MintInfo>,
        wrapped_native: Pubkey,
    ) -> Result<HashMap<Pubkey, u64>> {
        match self {
            Self::CoinGecko {
                client,
                endpoint,
                api_key,
                max_price_age,
            } => {
                let start = Instant::now();
                let answer = coingecko(
                    client,
                    endpoint,
                    api_key.as_deref(),
                    *max_price_age,
                    tokens,
                    mints,
                )
                .await;
                observe_source(self.name(), tokens.len(), &answer, start.elapsed());
                Ok(answer?
                    .into_iter()
                    .filter_map(|(token, price)| Some((token, price.ok()?)))
                    .collect())
            }
            Self::Driver {
                client,
                name,
                endpoint,
                probe_amount,
                probe_timeout,
            } => {
                driver(
                    name,
                    client,
                    endpoint,
                    tokens,
                    wrapped_native,
                    *probe_amount,
                    *probe_timeout,
                )
                .await
            }
        }
    }
}

/// Append a path to a configured base URL. `Url::join` resolves relative to
/// the last slash and would drop a final path segment of a base configured
/// without a trailing slash.
fn route(base: &Url, path: &str) -> Result<Url> {
    Url::parse(&format!("{}/{path}", base.as_str().trim_end_matches('/'))).context("source url")
}

/// The `simple/token_price` prices for the given mints, requested in chunks.
/// The configured endpoint addresses the route, so only the chain is appended.
/// A token CoinGecko does not price is absent, one whose price is older than
/// `max_price_age` is a [`StalePrice`].
async fn coingecko(
    client: &reqwest::Client,
    endpoint: &Url,
    api_key: Option<&str>,
    max_price_age: Duration,
    tokens: &[Pubkey],
    mints: &HashMap<Pubkey, MintInfo>,
) -> Result<HashMap<Pubkey, Result<u64, StalePrice>>> {
    let base = route(endpoint, "solana")?;
    // A caching proxy in front of the API keys on the URL, so the mint order
    // must not vary between lookups of the same token set.
    let mut sorted = tokens.to_vec();
    sorted.sort();
    let mut quoted: HashMap<String, Entry> = HashMap::new();
    for chunk in sorted.chunks(PRICES_CHUNK) {
        let mut url = base.clone();
        let addresses = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        url.query_pairs_mut()
            .append_pair("contract_addresses", &addresses)
            .append_pair("vs_currencies", "sol")
            .append_pair("precision", "full")
            .append_pair("include_last_updated_at", "true");
        let mut request = client.get(url);
        if let Some(key) = api_key {
            request = request.header(API_KEY_HEADER, key);
        }
        let response = request.send().await.context("price request")?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(RateLimited.into());
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!("price request answered {status}: {body}"));
        }
        quoted.extend(
            response
                .json::<HashMap<String, Entry>>()
                .await
                .context("price response")?,
        );
    }
    // An answer naming none of the asked mints is contract drift (a changed
    // key format, for example), not a market answer. Failing the source keeps
    // the drift loud and lets the next source try.
    if !quoted.is_empty()
        && tokens
            .iter()
            .all(|token| !quoted.contains_key(&token.to_string()))
    {
        return Err(anyhow!("price response keys match no requested mint"));
    }
    // CoinGecko prices a scaled UI amount mint per displayed token, and one
    // whole token displays as the multiplier's worth of them.
    let now = chrono::Utc::now().timestamp();
    Ok(tokens
        .iter()
        .filter_map(|token| {
            let mint = &mints[token];
            let multiplier = mint
                .scaled_ui_amount
                .map_or(1.0, |config| current_multiplier(&config, now));
            let entry = quoted.get(&token.to_string())?;
            let sol = entry.sol?;
            if !entry.is_fresh(now, max_price_age) {
                let stale = StalePrice {
                    last_updated_at: entry.last_updated_at,
                };
                tracing::debug!(%token, err = %stale, "token unpriced by CoinGecko");
                return Some((*token, Err(stale)));
            }
            let price = scale(sol * multiplier, mint.decimals)?;
            Some((*token, Ok(price)))
        })
        .collect())
}

/// The multiplier in effect at `unix_timestamp`: the scheduled one from its
/// timestamp on, the current one before.
fn current_multiplier(config: &ScaledUiAmountConfig, unix_timestamp: i64) -> f64 {
    if unix_timestamp >= i64::from(config.new_multiplier_effective_timestamp) {
        config.new_multiplier.into()
    } else {
        config.multiplier.into()
    }
}

/// Sell a fixed amount of wSOL for each token on the driver. The probe is
/// denominated in the native token so its economic size is the same for every
/// token, whatever one whole unit of it is worth. A token whose quote fails
/// is unpriced. A missing route is an answer, so the source fails only when
/// no quote succeeded and one of them failed with another error. Each quote
/// records its own `price_estimates` result and duration.
async fn driver(
    name: &str,
    client: &reqwest::Client,
    endpoint: &Url,
    tokens: &[Pubkey],
    wrapped_native: Pubkey,
    probe_amount: u64,
    probe_timeout: Duration,
) -> Result<HashMap<Pubkey, u64>> {
    let url = route(endpoint, "quote")?;
    let quotes: Vec<_> = stream::iter(tokens.iter().copied().map(|token| {
        let url = url.clone();
        async move {
            let start = Instant::now();
            let quote = quote(
                client,
                url,
                token,
                wrapped_native,
                probe_amount,
                probe_timeout,
            )
            .await;
            let price = quote.as_ref().ok().and_then(implied_price);
            let result = match (&quote, price) {
                (Err(result), _) => *result,
                (Ok(_), Some(_)) => "success",
                (Ok(_), None) => "estimator_internal_error",
            };
            observe(name, result, 1, start.elapsed());
            (result, quote.is_ok().then_some((token, price)))
        }
    }))
    .buffer_unordered(DRIVER_CONCURRENCY)
    .collect()
    .await;
    if quotes.iter().all(|(_, quote)| quote.is_none())
        && quotes.iter().any(|(result, _)| *result != "no_liquidity")
    {
        return Err(anyhow!("no quote succeeded"));
    }
    Ok(quotes
        .into_iter()
        .filter_map(|(_, quote)| quote)
        .filter_map(|(token, price)| Some((token, price?)))
        .collect())
}

/// Ask the driver to sell the probe into `token`. An error is the
/// `price_estimates` result the failure counts as: `QuotingFailed` means no
/// route, 429 rate limiting, anything else a driver fault.
async fn quote(
    client: &reqwest::Client,
    url: Url,
    token: Pubkey,
    wrapped_native: Pubkey,
    probe_amount: u64,
    probe_timeout: Duration,
) -> Result<QuoteResponse, &'static str> {
    let request = QuoteRequest {
        sell_token: wrapped_native,
        buy_token: token,
        amount: probe_amount,
        kind: "sell",
        deadline: chrono::Utc::now() + probe_timeout.saturating_sub(RESPONSE_RESERVE),
    };
    let response = client
        .post(url)
        .json(&request)
        .timeout(probe_timeout)
        .send()
        .await
        .map_err(|_| "estimator_internal_error")?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err("rate_limited");
    }
    if !status.is_success() {
        return Err(match response.json::<ErrorBody>().await {
            Ok(error) if error.kind == "QuotingFailed" => "no_liquidity",
            _ => "estimator_internal_error",
        });
    }
    response
        .json()
        .await
        .map_err(|_| "estimator_internal_error")
}

/// The price a quote implies: lamports per token atom scaled by 10^9.
/// `None` outside the scaled range: clamping would let it outrank every real
/// one.
fn implied_price(quote: &QuoteResponse) -> Option<u64> {
    // `sell_amount` is in lamports, `buy_amount` in token atoms.
    let price = (u128::from(quote.sell_amount) * u128::from(Solana::NATIVE_PRICE_DENOMINATOR))
        .checked_div(u128::from(quote.buy_amount))?;
    u64::try_from(price).ok().filter(|price| *price > 0)
}

/// Records one source request: a result and the request's duration per asked
/// token. Requests cancelled once enough prices arrived record nothing.
fn observe_source(
    source: &str,
    asked: usize,
    answer: &Result<HashMap<Pubkey, Result<u64, StalePrice>>>,
    elapsed: Duration,
) {
    match answer {
        Ok(prices) => {
            let stale = prices.values().filter(|price| price.is_err()).count();
            observe(source, "success", prices.len() - stale, elapsed);
            observe(source, "stale", stale, elapsed);
            observe(
                source,
                "no_liquidity",
                asked.saturating_sub(prices.len()),
                elapsed,
            );
        }
        Err(err) if err.is::<RateLimited>() => observe(source, "rate_limited", asked, elapsed),
        Err(_) => observe(source, "estimator_internal_error", asked, elapsed),
    }
}

/// Records `tokens` estimates of `source` that ended in `result` after
/// `elapsed`.
fn observe(source: &str, result: &str, tokens: usize, elapsed: Duration) {
    let metrics = metrics();
    metrics
        .price_estimates
        .with_label_values(&[source, result])
        .inc_by(tokens as u64);
    let times = metrics.price_estimation_times.with_label_values(&[source]);
    for _ in 0..tokens {
        times.observe(elapsed.as_secs_f64());
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Cached price lookups by result, `hits` or `misses`.
    #[metric(labels("result"))]
    native_price_cache_access: prometheus::IntCounterVec,
    /// Tokens in the price cache, priced or not.
    native_price_cache_size: prometheus::IntGauge,
    /// Tokens asked of each price source, by result.
    #[metric(labels("estimator_type", "result"))]
    price_estimates: prometheus::IntCounterVec,
    /// Duration of each token's estimate. A CoinGecko batch prices its
    /// tokens at once, so they share its duration.
    #[metric(labels("estimator_type"))]
    price_estimation_times: prometheus::HistogramVec,
    /// Tokens refetched by the background refresh.
    native_price_cache_background_updates: prometheus::IntCounter,
    /// Tokens each source quoted the best price for.
    #[metric(labels("estimator_type", "order_kind"))]
    competition_price_estimator_queries_won: prometheus::IntCounterVec,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
}

/// A whole-token price in SOL converted to the scaled atom price:
/// `price * 10^(18 - decimals)`. `None` for a price that is not a positive
/// real number, rounds below one atom of value, or does not fit the scaled
/// range: those tokens count as unpriced. Clamping instead would let a
/// nonsense price outrank every real one.
fn scale(price: f64, decimals: u8) -> Option<u64> {
    if !price.is_normal() || price <= 0.0 {
        return None;
    }
    let scaled = price * 10f64.powi(18 - i32::from(decimals));
    if !scaled.is_finite() || scaled < 1.0 || scaled >= u64::MAX as f64 {
        return None;
    }
    Some(scaled as u64)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        axum::http::StatusCode,
        cow_solana_rpc::{Mocks, MocksMap, RpcRequest},
        spl_token_2022_interface::extension::{
            BaseStateWithExtensionsMut,
            ExtensionType,
            mint_close_authority::MintCloseAuthority,
        },
        std::{
            num::NonZero,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        },
    };

    fn coingecko_config(endpoint: Url) -> config::NativePrices {
        native_prices(Some(endpoint), vec![vec![COINGECKO]], 2)
    }

    const COINGECKO: config::NativePriceEstimator = config::NativePriceEstimator::CoinGecko;

    fn driver(name: &str, url: Url) -> config::NativePriceEstimator {
        config::NativePriceEstimator::Driver {
            name: name.to_owned(),
            url,
        }
    }

    /// The config of the given stages, with CoinGecko at `coingecko` when the
    /// stages name it.
    fn native_prices(
        coingecko: Option<Url>,
        stages: Vec<Vec<config::NativePriceEstimator>>,
        results_required: usize,
    ) -> config::NativePrices {
        config::NativePrices {
            estimators: stages,
            results_required: NonZero::new(results_required).unwrap(),
            ttl: Duration::from_secs(60),
            driver_probe_lamports: PROBE_LAMPORTS,
            driver_probe_timeout: Duration::from_secs(5),
            coin_gecko: config::CoinGecko {
                url: coingecko.unwrap_or_else(|| config::CoinGecko::default().url),
                ..Default::default()
            },
        }
    }

    /// The probe the driver tests quote with: a tenth of a SOL.
    const PROBE_LAMPORTS: u64 = 100_000_000;

    fn mint_mocks(mints: usize) -> Mocks {
        Mocks::from([(
            RpcRequest::GetMultipleAccounts,
            serde_json::json!({
                "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                "value": (0..mints).map(|_| crate::tests::mint_account_json(6)).collect::<Vec<_>>(),
            }),
        )])
    }

    /// Serve a fixed CoinGecko response at the given path after `delay`,
    /// counting requests. An entry without an update time is served as
    /// updated now.
    async fn coingecko_server_at(
        path: &str,
        mut response: serde_json::Value,
        delay: Duration,
    ) -> (Url, Arc<AtomicUsize>) {
        let now = chrono::Utc::now().timestamp();
        for entry in response.as_object_mut().into_iter().flatten() {
            if let Some(entry) = entry.1.as_object_mut() {
                entry.entry("last_updated_at").or_insert(now.into());
            }
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = axum::Router::new().route(
            path,
            axum::routing::get(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                let response = response.clone();
                async move {
                    tokio::time::sleep(delay).await;
                    axum::Json(response)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/").parse().unwrap(), requests)
    }

    async fn coingecko_server_delayed(
        response: serde_json::Value,
        delay: Duration,
    ) -> (Url, Arc<AtomicUsize>) {
        let (root, requests) =
            coingecko_server_at("/simple/token_price/solana", response, delay).await;
        (
            format!("{root}simple/token_price").parse().unwrap(),
            requests,
        )
    }

    async fn coingecko_server(response: serde_json::Value) -> (Url, Arc<AtomicUsize>) {
        coingecko_server_delayed(response, Duration::ZERO).await
    }

    /// Serve one fixed driver quote: the probe the request asks for sells
    /// into `buy_amount` token atoms.
    async fn driver_server(buy_amount: u64) -> Url {
        driver_server_delayed(buy_amount, Duration::ZERO).await
    }

    /// [`driver_server`] answering after `delay`.
    async fn driver_server_delayed(buy_amount: u64, delay: Duration) -> Url {
        let app = axum::Router::new().route(
            "/quote",
            axum::routing::post(
                move |axum::Json(request): axum::Json<serde_json::Value>| async move {
                    assert_eq!(request["kind"], "sell", "the probe sells the native token");
                    tokio::time::sleep(delay).await;
                    axum::Json(serde_json::json!({
                        "sellAmount": request["amount"],
                        "buyAmount": buy_amount.to_string(),
                        "solver": Pubkey::new_unique().to_string(),
                    }))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/").parse().unwrap()
    }

    #[test]
    fn scales_whole_token_prices_to_atoms() {
        // A 6-decimals token at 0.005 SOL: 0.005 * 10^12.
        assert_eq!(scale(0.005, 6), Some(5_000_000_000));
        // The native token itself: 1.0 * 10^9.
        assert_eq!(scale(1.0, 9), Some(Solana::NATIVE_PRICE_DENOMINATOR));
        assert_eq!(scale(0.0, 6), None);
        assert_eq!(scale(-1.0, 6), None);
        assert_eq!(scale(f64::NAN, 6), None);
        assert_eq!(scale(f64::INFINITY, 6), None);
        // Beyond the scaled range: unpriced beats ranking first on nonsense.
        assert_eq!(scale(f64::MAX, 0), None);
        assert_eq!(scale(1e9, 0), None);
    }

    /// SOL, wrapped or native, is priced at the denominator without any
    /// lookup: the estimators here are dead and so is the RPC.
    #[tokio::test]
    async fn prices_the_native_mint_locally() {
        let wrapped = Pubkey::new_unique();
        let native = Pubkey::new_from_array(NATIVE_SOL.0);
        let prices = NativePrices::new(
            &coingecko_config("http://127.0.0.1:1/".parse().unwrap()),
            SolanaRPC::new_mock_with_mocks(Mocks::default()),
            wrapped,
        );
        let result = prices
            .prices(HashSet::from([wrapped, native]))
            .await
            .unwrap();
        assert_eq!(result[&wrapped], Solana::NATIVE_PRICE_DENOMINATOR);
        assert_eq!(result[&native], Solana::NATIVE_PRICE_DENOMINATOR);
    }

    /// Without sources every token prices at the denominator and nothing is
    /// fetched: the RPC here is dead.
    #[tokio::test]
    async fn prices_at_the_denominator_without_sources() {
        let token = Pubkey::new_unique();
        let prices = NativePrices::new(
            &native_prices(None, Vec::new(), 2),
            SolanaRPC::new_mock_with_mocks(Mocks::default()),
            Pubkey::new_unique(),
        );
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert_eq!(result[&token], Solana::NATIVE_PRICE_DENOMINATOR);
    }

    /// A listed token is priced through its decimals, an unlisted one is
    /// absent, and the second call is served from the cache.
    #[tokio::test]
    async fn prices_and_caches_auction_tokens() {
        let listed = Pubkey::new_unique();
        let unlisted = Pubkey::new_unique();
        let (endpoint, requests) = coingecko_server(serde_json::json!({
            listed.to_string(): { "sol": 0.005 },
        }))
        .await;
        let prices = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks(mint_mocks(2)),
            Pubkey::new_unique(),
        );

        let result = prices
            .prices(HashSet::from([listed, unlisted]))
            .await
            .unwrap();
        assert_eq!(result.get(&listed), Some(&5_000_000_000));
        assert_eq!(result.get(&unlisted), None);

        // Both mints are cached, the unlisted one negatively: the RPC mock
        // is consumed and the endpoint sees no second request.
        let result = prices
            .prices(HashSet::from([listed, unlisted]))
            .await
            .unwrap();
        assert_eq!(result.get(&listed), Some(&5_000_000_000));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    /// An endpoint configured without a trailing slash keeps its base path.
    #[tokio::test]
    async fn endpoint_path_survives_a_missing_trailing_slash() {
        let listed = Pubkey::new_unique();
        let (endpoint, _) = coingecko_server_at(
            "/api/v3/simple/token_price/solana",
            serde_json::json!({ listed.to_string(): { "sol": 0.005 } }),
            Duration::ZERO,
        )
        .await;
        let endpoint = format!("{}api/v3/simple/token_price", endpoint.as_str())
            .parse()
            .unwrap();
        let prices = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );

        let result = prices.prices(HashSet::from([listed])).await.unwrap();
        assert_eq!(result.get(&listed), Some(&5_000_000_000));
    }

    /// A Token-2022 mint with extensions reads its decimals like a classic
    /// mint, so its token gets priced.
    #[tokio::test]
    async fn token_2022_mints_with_extensions_are_priced() {
        let listed = Pubkey::new_unique();
        let (endpoint, _) =
            coingecko_server(serde_json::json!({ listed.to_string(): { "sol": 0.005 } })).await;
        let mint = solana_testlib::token_2022_mint(&[ExtensionType::MintCloseAuthority], |mint| {
            mint.init_extension::<MintCloseAuthority>(true).unwrap();
        });
        let mocks = Mocks::from([(
            RpcRequest::GetMultipleAccounts,
            serde_json::json!({
                "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                "value": [solana_testlib::account_json(&mint)],
            }),
        )]);
        let prices = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks(mocks),
            Pubkey::new_unique(),
        );

        let result = prices.prices(HashSet::from([listed])).await.unwrap();
        assert_eq!(result.get(&listed), Some(&5_000_000_000));
    }

    /// A mint that does not unpack counts as unpriced: the lookup succeeds
    /// without it and the verdict is cached.
    #[tokio::test]
    async fn unreadable_mints_count_as_unpriced() {
        let token = Pubkey::new_unique();
        let (endpoint, requests) = coingecko_server(serde_json::json!({})).await;
        // A one-byte account is no mint layout.
        let mocks = Mocks::from([(
            RpcRequest::GetMultipleAccounts,
            serde_json::json!({
                "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                "value": [{
                    "lamports": 1u64,
                    "data": ["AA==", "base64"],
                    "owner": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                    "executable": false,
                    "rentEpoch": 0u64,
                    "space": 1u64,
                }],
            }),
        )]);
        let prices = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks(mocks),
            Pubkey::new_unique(),
        );

        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert!(result.is_empty());
        // Nothing was priceable, so no source was asked, and the verdict is
        // cached: the consumed RPC mock would fail a refetch.
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert!(result.is_empty());
    }

    /// The refresher refetches the maintained token on its own, and the next
    /// lookup is served from the refreshed cache.
    #[tokio::test]
    async fn refreshes_maintained_prices_in_the_background() {
        let listed = Pubkey::new_unique();
        let (endpoint, requests) = coingecko_server(serde_json::json!({
            listed.to_string(): { "sol": 0.005 },
        }))
        .await;
        let prices = NativePrices::new(
            &config::NativePrices {
                ttl: Duration::from_millis(600),
                ..coingecko_config(endpoint)
            },
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );

        let result = prices.prices(HashSet::from([listed])).await.unwrap();
        assert_eq!(result.get(&listed), Some(&5_000_000_000));
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        // The background pass refetches without another lookup.
        for _ in 0..200 {
            if requests.load(Ordering::Relaxed) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(requests.load(Ordering::Relaxed) >= 2);
        let result = prices.prices(HashSet::from([listed])).await.unwrap();
        assert_eq!(result.get(&listed), Some(&5_000_000_000));
    }

    /// A quote for one token must not shrink the refresher's maintained set
    /// to it.
    #[tokio::test]
    async fn single_lookups_leave_the_maintained_set_alone() {
        let [cut_a, cut_b, quoted, unpriced] = std::array::from_fn(|_| Pubkey::new_unique());
        let NativePrices::Configured(inner) = NativePrices::seeded([
            (cut_a, Some(1)),
            (cut_b, Some(2)),
            (quoted, Some(3)),
            (unpriced, None),
        ]) else {
            unreachable!("seeded lookups are configured");
        };
        let prices = NativePrices::Configured(Arc::clone(&inner));
        prices.prices(HashSet::from([cut_a, cut_b])).await.unwrap();

        assert_eq!(prices.price(quoted).await.unwrap(), Some(3));
        assert_eq!(prices.price(unpriced).await.unwrap(), None);
        assert_eq!(
            *inner.maintained.lock().unwrap(),
            HashSet::from([cut_a, cut_b])
        );
    }

    #[tokio::test]
    async fn concurrent_single_lookups_share_a_fetch() {
        let token = Pubkey::new_unique();
        let (endpoint, requests) = coingecko_server(serde_json::json!({
            token.to_string(): { "sol": 0.005 },
        }))
        .await;
        let prices = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );

        let (first, second) = futures::join!(prices.price(token), prices.price(token));
        assert_eq!(first.unwrap(), Some(5_000_000_000));
        assert_eq!(second.unwrap(), Some(5_000_000_000));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    /// A waiter that gives up leaves the fetch running, so the next lookup
    /// reads the verdict from the cache instead of asking the source again.
    #[tokio::test]
    async fn abandoned_single_lookups_still_fill_the_cache() {
        let token = Pubkey::new_unique();
        let delay = Duration::from_millis(100);
        let (endpoint, requests) = coingecko_server_delayed(
            serde_json::json!({ token.to_string(): { "sol": 0.005 } }),
            delay,
        )
        .await;
        let prices = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );

        let abandoned = tokio::time::timeout(delay / 10, prices.price(token)).await;
        assert!(
            abandoned.is_err(),
            "the waiter gives up before the source answers"
        );
        tokio::time::sleep(delay * 3).await;

        assert_eq!(prices.price(token).await.unwrap(), Some(5_000_000_000));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    /// The price cache evicts down to its cap, so a long-running autopilot
    /// cannot grow it with every mint it ever saw.
    #[tokio::test]
    async fn price_cache_stays_bounded() {
        let entries = (0..=MAX_CACHE_SIZE).map(|_| (Pubkey::new_unique(), Some(1)));
        let NativePrices::Configured(inner) = NativePrices::seeded(entries) else {
            unreachable!("seeded lookups are configured");
        };
        inner.prices.run_pending_tasks();
        assert!(inner.prices.entry_count() <= MAX_CACHE_SIZE);
    }

    /// A token CoinGecko does not list falls through to the driver, which
    /// prices it by quoting some wSOL amount into the token.
    #[tokio::test]
    async fn falls_back_to_the_driver_source() {
        let token = Pubkey::new_unique();
        let (coingecko_url, _) = coingecko_server(serde_json::json!({})).await;
        // The 0.1 SOL probe sells into 20 whole 6-decimals tokens, so one
        // token is worth 0.005 SOL.
        let baseline = driver_server(20_000_000).await;
        let prices = NativePrices::new(
            &native_prices(
                Some(coingecko_url),
                vec![vec![COINGECKO], vec![driver("baseline", baseline)]],
                2,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        // 10^8 lamports per 2*10^7 atoms, scaled by 10^9.
        assert_eq!(result.get(&token), Some(&5_000_000_000));
    }

    /// A CoinGecko price older than the configured age, or without an update
    /// time, counts as stale: the driver prices the token instead.
    #[tokio::test]
    async fn stale_coingecko_prices_fall_back_to_the_driver_source() {
        let stale = Pubkey::new_unique();
        let undated = Pubkey::new_unique();
        let fresh = Pubkey::new_unique();
        let now = chrono::Utc::now().timestamp();
        let max_price_age = Duration::from_mins(10);
        let expired = now - max_price_age.as_secs().cast_signed() - 60;
        // Inside the default age, so the configured one is what drops it.
        assert!(max_price_age < config::CoinGecko::default().max_price_age);
        let (coingecko_url, _) = coingecko_server(serde_json::json!({
            stale.to_string(): { "sol": 0.02, "last_updated_at": expired },
            undated.to_string(): { "sol": 0.02, "last_updated_at": null },
            fresh.to_string(): { "sol": 0.02, "last_updated_at": now },
        }))
        .await;
        // The 0.1 SOL probe sells into 20 whole 6-decimals tokens, so one
        // token is worth 0.005 SOL.
        let baseline = driver_server(20_000_000).await;
        let mut config = native_prices(
            Some(coingecko_url),
            vec![vec![COINGECKO], vec![driver("baseline", baseline)]],
            1,
        );
        config.coin_gecko.max_price_age = max_price_age;
        let prices = NativePrices::new(
            &config,
            SolanaRPC::new_mock_with_mocks(mint_mocks(3)),
            Pubkey::new_unique(),
        );
        let estimates = |result: &str| {
            metrics()
                .price_estimates
                .with_label_values(&["CoinGecko", result])
                .get()
        };
        let stale_before = estimates("stale");
        let result = prices
            .prices(HashSet::from([stale, undated, fresh]))
            .await
            .unwrap();
        assert_eq!(result.get(&stale), Some(&5_000_000_000));
        assert_eq!(result.get(&undated), Some(&5_000_000_000));
        assert_eq!(result.get(&fresh), Some(&20_000_000_000));
        // Only this test serves stale prices, so the count is its own.
        assert_eq!(estimates("stale"), stale_before + 2);
    }

    /// A stage's sources are asked together, so a lookup takes one probe's
    /// time rather than their sum, and the probe selling into the most atoms
    /// sets the price.
    #[tokio::test]
    async fn a_stage_runs_at_once_and_the_best_route_wins() {
        let token = Pubkey::new_unique();
        let (coingecko_url, _) = coingecko_server(serde_json::json!({})).await;
        let delay = Duration::from_millis(500);
        let worse = driver_server_delayed(10_000_000, delay).await;
        let better = driver_server_delayed(20_000_000, delay).await;
        let prices = NativePrices::new(
            &native_prices(
                Some(coingecko_url),
                vec![
                    vec![COINGECKO],
                    vec![driver("worse-route", worse), driver("better-route", better)],
                ],
                2,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let wins = |source: &str| {
            metrics()
                .competition_price_estimator_queries_won
                .with_label_values(&[source, "buy"])
                .get()
        };
        let (better_wins, worse_wins) = (wins("better-route"), wins("worse-route"));
        let started = Instant::now();
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert!(
            started.elapsed() < delay * 2,
            "the probes ran one after another"
        );
        // 10^8 lamports per 2*10^7 atoms, scaled by 10^9.
        assert_eq!(result.get(&token), Some(&5_000_000_000));
        assert_eq!(wins("better-route"), better_wins + 1);
        assert_eq!(wins("worse-route"), worse_wins);
    }

    /// With the required prices in, the rest of the stage is dropped: a
    /// hanging driver does not hold the lookup, and the later stage is never
    /// asked.
    #[tokio::test]
    async fn a_lookup_stops_at_the_required_prices() {
        let token = Pubkey::new_unique();
        let fast = driver_server(20_000_000).await;
        let hanging = driver_server_delayed(10_000_000, Duration::from_secs(30)).await;
        let (coingecko_url, requests) = coingecko_server(serde_json::json!({})).await;
        let prices = NativePrices::new(
            &native_prices(
                Some(coingecko_url),
                vec![
                    vec![driver("fast", fast), driver("hanging", hanging)],
                    vec![COINGECKO],
                ],
                1,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let started = Instant::now();
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the lookup waited"
        );
        assert_eq!(result.get(&token), Some(&5_000_000_000));
        assert_eq!(requests.load(Ordering::Relaxed), 0);
    }

    /// A stage with fewer sources than the prices still missing starts
    /// together with the next one.
    #[tokio::test]
    async fn stages_start_together_while_short_of_prices() {
        let token = Pubkey::new_unique();
        let delay = Duration::from_millis(500);
        let worse = driver_server_delayed(10_000_000, delay).await;
        let better = driver_server_delayed(20_000_000, delay).await;
        let prices = NativePrices::new(
            &native_prices(
                None,
                vec![vec![driver("worse", worse)], vec![driver("better", better)]],
                2,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let started = Instant::now();
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert!(
            started.elapsed() < delay * 2,
            "the stages ran one after another"
        );
        assert_eq!(result.get(&token), Some(&5_000_000_000));
    }

    /// CoinGecko quotes a scaled UI amount mint per displayed token, so its
    /// price counts the multiplier.
    #[tokio::test]
    async fn scaled_ui_amount_mints_price_through_their_multiplier() {
        let token = Pubkey::new_unique();
        let (coingecko, requests) =
            coingecko_server(serde_json::json!({ token.to_string(): { "sol": 0.01 } })).await;
        // One whole token displays as two, so it is worth two quoted ones.
        let mint = solana_testlib::token_2022_mint(&[ExtensionType::ScaledUiAmount], |mint| {
            let config = mint.init_extension::<ScaledUiAmountConfig>(true).unwrap();
            config.multiplier = 2.0.into();
            config.new_multiplier = 2.0.into();
        });
        let mocks = Mocks::from([(
            RpcRequest::GetMultipleAccounts,
            serde_json::json!({
                "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                "value": [solana_testlib::account_json(&mint)],
            }),
        )]);
        let prices = NativePrices::new(
            &coingecko_config(coingecko),
            SolanaRPC::new_mock_with_mocks(mocks),
            Pubkey::new_unique(),
        );
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        // 0.02 SOL per whole 6-decimals token: 0.02 * 10^12.
        assert_eq!(result.get(&token), Some(&20_000_000_000));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    /// Decimals never change, so a plain mint is read once. A scaled UI amount
    /// mint is read again after [`MINT_TTL`]: its multiplier schedule may have
    /// been replaced.
    #[tokio::test]
    async fn only_scaled_ui_amount_mints_are_read_again() {
        let plain = Pubkey::new_unique();
        let scaled = Pubkey::new_unique();
        let scaled_mint = |multiplier: f64| {
            solana_testlib::token_2022_mint(&[ExtensionType::ScaledUiAmount], |mint| {
                let config = mint.init_extension::<ScaledUiAmountConfig>(true).unwrap();
                config.multiplier = multiplier.into();
                config.new_multiplier = multiplier.into();
            })
        };
        // The first read answers both mints, the second answers only the
        // scaled one with a new multiplier: a refetch of the plain mint would
        // land that answer on it.
        let mocks: MocksMap = [
            (
                RpcRequest::GetMultipleAccounts,
                serde_json::json!({
                    "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                    "value": [
                        crate::tests::mint_account_json(6),
                        solana_testlib::account_json(&scaled_mint(1.0)),
                    ],
                }),
            ),
            (
                RpcRequest::GetMultipleAccounts,
                serde_json::json!({
                    "context": {"slot": 1u64, "apiVersion": "2.0.0"},
                    "value": [solana_testlib::account_json(&scaled_mint(2.0))],
                }),
            ),
        ]
        .into_iter()
        .collect();
        let (endpoint, _) = coingecko_server(serde_json::json!({})).await;
        let NativePrices::Configured(inner) = NativePrices::new(
            &coingecko_config(endpoint),
            SolanaRPC::new_mock_with_mocks_map(mocks),
            Pubkey::new_unique(),
        ) else {
            unreachable!("a configured source makes a configured lookup");
        };

        let now = Instant::now();
        let mints = inner.mints(&[plain, scaled], now).await.unwrap();
        assert!(mints[&plain].scaled_ui_amount.is_none());
        assert_eq!(
            f64::from(mints[&scaled].scaled_ui_amount.unwrap().multiplier),
            1.0
        );

        let later = now + 2 * MINT_TTL;
        let mints = inner.mints(&[plain, scaled], later).await.unwrap();
        assert!(mints[&plain].scaled_ui_amount.is_none());
        assert_eq!(
            f64::from(mints[&scaled].scaled_ui_amount.unwrap().multiplier),
            2.0
        );
    }

    /// A scheduled multiplier applies from its timestamp on.
    #[test]
    fn scheduled_multipliers_apply_at_their_timestamp() {
        let config = ScaledUiAmountConfig {
            multiplier: 1.0.into(),
            new_multiplier_effective_timestamp: 100i64.into(),
            new_multiplier: 2.0.into(),
            ..Default::default()
        };
        assert_eq!(current_multiplier(&config, 99), 1.0);
        assert_eq!(current_multiplier(&config, 100), 2.0);
    }

    /// Each probe records one result and one duration: a priced quote, no
    /// route, a driver fault and rate limiting each count apart.
    #[tokio::test]
    async fn driver_probes_count_their_own_results() {
        let [priced, no_route, fault, limited] = std::array::from_fn(|_| Pubkey::new_unique());
        let errors = HashMap::from([
            (
                no_route.to_string(),
                (StatusCode::BAD_REQUEST, "QuotingFailed"),
            ),
            (fault.to_string(), (StatusCode::BAD_REQUEST, "SolverFailed")),
            (limited.to_string(), (StatusCode::TOO_MANY_REQUESTS, "")),
        ]);
        let app = axum::Router::new().route(
            "/quote",
            axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                let error = errors.get(request["buyToken"].as_str().unwrap()).copied();
                async move {
                    match error {
                        Some((status, kind)) => {
                            (status, axum::Json(serde_json::json!({ "kind": kind })))
                        }
                        None => (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "sellAmount": request["amount"],
                                "buyAmount": "20000000",
                            })),
                        ),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("http://{addr}/").parse().unwrap();
        let prices = NativePrices::new(
            &native_prices(None, vec![vec![driver("mixed-answers", url)]], 1),
            SolanaRPC::new_mock_with_mocks(mint_mocks(4)),
            Pubkey::new_unique(),
        );
        let result = prices
            .prices(HashSet::from([priced, no_route, fault, limited]))
            .await
            .unwrap();
        assert_eq!(result.keys().collect::<Vec<_>>(), vec![&priced]);
        for outcome in [
            "success",
            "no_liquidity",
            "estimator_internal_error",
            "rate_limited",
        ] {
            let count = metrics()
                .price_estimates
                .with_label_values(&["mixed-answers", outcome])
                .get();
            assert_eq!(count, 1, "{outcome}");
        }
        let durations = metrics()
            .price_estimation_times
            .with_label_values(&["mixed-answers"])
            .get_sample_count();
        assert_eq!(durations, 4);
    }

    /// With every estimator down the lookup fails, with one of them down it
    /// degrades to the answering ones.
    #[tokio::test]
    async fn fails_closed_only_when_every_source_fails() {
        let token = Pubkey::new_unique();
        let dead: Url = "http://127.0.0.1:1/".parse().unwrap();
        let prices = NativePrices::new(
            &native_prices(Some(dead.clone()), vec![vec![COINGECKO]], 2),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        assert!(prices.prices(HashSet::from([token])).await.is_err());

        let baseline = driver_server(20_000_000).await;
        let prices = NativePrices::new(
            &native_prices(
                Some(dead),
                vec![vec![COINGECKO], vec![driver("baseline", baseline)]],
                2,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert_eq!(result.get(&token), Some(&5_000_000_000));
    }

    /// With CoinGecko down and the driver finding no route, the lookup leaves
    /// the token unpriced instead of failing.
    #[tokio::test]
    async fn a_missing_route_does_not_fail_the_lookup() {
        let token = Pubkey::new_unique();
        let app = axum::Router::new().route(
            "/quote",
            axum::routing::post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({ "kind": "QuotingFailed" })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dead: Url = "http://127.0.0.1:1/".parse().unwrap();
        let no_route: Url = format!("http://{addr}/").parse().unwrap();
        let prices = NativePrices::new(
            &native_prices(
                Some(dead),
                vec![vec![COINGECKO], vec![driver("no-route", no_route)]],
                1,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert!(result.is_empty());
    }

    /// A token no source prices is cached as unpriced even when a source
    /// failed, so the next lookup does not ask the sources again.
    #[tokio::test]
    async fn caches_unpriced_tokens_when_a_source_fails() {
        let token = Pubkey::new_unique();
        let (coingecko, requests) = coingecko_server(serde_json::json!({})).await;
        let dead: Url = "http://127.0.0.1:1/".parse().unwrap();
        let prices = NativePrices::new(
            &native_prices(
                Some(coingecko),
                vec![vec![COINGECKO], vec![driver("dead", dead)]],
                1,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        for _ in 0..2 {
            let result = prices.prices(HashSet::from([token])).await.unwrap();
            assert!(result.is_empty());
        }
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    /// A pass where the only source pricing a token fails keeps its live
    /// price.
    #[tokio::test]
    async fn a_failed_pass_keeps_live_prices() {
        let token = Pubkey::new_unique();
        let (coingecko, _) = coingecko_server(serde_json::json!({})).await;
        // Quotes once, then fails every probe.
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let app = axum::Router::new().route(
            "/quote",
            axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                let first = counter.fetch_add(1, Ordering::Relaxed) == 0;
                async move {
                    if !first {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(serde_json::json!({})),
                        );
                    }
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "sellAmount": request["amount"],
                            "buyAmount": "20000000",
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let prices = NativePrices::new(
            &native_prices(
                Some(coingecko),
                vec![
                    vec![COINGECKO],
                    vec![driver("flaky", format!("http://{addr}/").parse().unwrap())],
                ],
                1,
            ),
            SolanaRPC::new_mock_with_mocks(mint_mocks(1)),
            Pubkey::new_unique(),
        );
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert_eq!(result.get(&token), Some(&5_000_000_000));

        // A refresher pass while the driver is down.
        let NativePrices::Configured(inner) = &prices else {
            unreachable!("the config has sources");
        };
        inner.fetch_into_cache(&[token]).await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        let result = prices.prices(HashSet::from([token])).await.unwrap();
        assert_eq!(result.get(&token), Some(&5_000_000_000));
    }
}
