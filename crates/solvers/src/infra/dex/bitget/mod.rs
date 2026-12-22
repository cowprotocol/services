use {
    crate::{
        domain::{auction, dex, eth, order},
        util,
    },
    alloy::primitives::{Address, U256},
    base64::prelude::*,
    bigdecimal::{BigDecimal, RoundingMode},
    ethrpc::block_stream::CurrentBlockWatcher,
    hmac::{Hmac, Mac},
    number::conversions::{big_decimal_to_u256, u256_to_big_uint},
    sha2::Sha256,
    std::{
        collections::BTreeMap,
        sync::atomic::{self, AtomicU64},
    },
    tracing::Instrument,
};

/// Convert a U256 wei amount to a decimal string using the token's decimals.
/// e.g., 1000000000000000000 with 18 decimals → "1"
fn wei_to_decimal(amount: U256, decimals: u8) -> BigDecimal {
    BigDecimal::new(u256_to_big_uint(&amount).into(), i64::from(decimals)).normalized()
}

/// Rounding direction for converting Bitget's decimal responses to wei.
///
/// Bitget can return more decimal digits than the token has (e.g.
/// `"1.1234567"` for 6-decimal USDC), so we have to round to the nearest
/// base unit. We pick the direction that, when our reported amount and
/// the swap's actual amount disagree, leaves the GPv2Settlement contract
/// holding *more* tokens than it owes (rather than fewer). Holding fewer
/// would cause an ERC20 transfer to revert during settlement.
#[derive(Clone, Copy)]
enum Round {
    /// For input amounts (what we pay/approve). Rounds 1.1234567 USDC up
    /// to 1123457 base units (vs. 1123456 for `Down`), so the allowance
    /// and pulled funds cover the swap's actual input. Under-pulling
    /// causes a settlement revert.
    Up,
    /// For output amounts (what we report as received). Rounds 1.1234567
    /// USDC down to 1123456 base units (vs. 1123457 for `Up`), so we
    /// don't claim more buy tokens than the swap delivered. Over-claiming
    /// causes a settlement revert.
    Down,
}

/// Convert a decimal amount (from an API response) to U256 wei using the
/// given rounding direction. e.g.
/// `decimal_to_wei("1964.365496", 6, Down) → 1964365496`.
fn decimal_to_wei(amount: &BigDecimal, decimals: u8, round: Round) -> Result<U256, Error> {
    let scaled = amount * BigDecimal::new(1.into(), -i64::from(decimals));
    let mode = match round {
        Round::Up => RoundingMode::Up,
        Round::Down => RoundingMode::Down,
    };
    big_decimal_to_u256(&scaled.with_scale_round(0, mode)).ok_or(Error::AmountConversionFailed)
}

mod dto;

/// Default Bitget swap API base endpoint.
pub const DEFAULT_ENDPOINT: &str = "https://bopenapi.bgwapi.io/bgw-pro/swapx/pro/";

/// Default API path used for signature computation. When a proxy endpoint is
/// configured, the request URL differs from the canonical path that Bitget
/// expects in the signature.
const SIGNATURE_API_PATH: &str = "/bgw-pro/swapx/pro/";

/// Bitget API path for getting swap calldata (sell orders, exact-in).
const SWAP_PATH: &str = "swap";

/// Bitget API path for the reverse-quote swap endpoint (buy orders,
/// `requestMode = "minAmountOut"`).
const SWAP_REVERSE_PATH: &str = "swapr";

/// Bindings to the Bitget swap API.
pub struct Bitget {
    client: super::Client,
    endpoint: reqwest::Url,
    api_key: String,
    api_secret: String,
    partner_code: String,
    chain_name: dto::ChainName,
    settlement_contract: Address,
    enable_buy_orders: bool,
}

pub struct Config {
    /// The base URL for the Bitget swap API.
    pub endpoint: reqwest::Url,

    pub chain_id: eth::ChainId,

    pub settlement_contract: Address,

    /// Credentials used to access Bitget API.
    pub credentials: BitgetCredentialsConfig,

    /// Partner code sent in the `Partner-Code` header.
    pub partner_code: String,

    /// The stream that yields every new block.
    pub block_stream: Option<CurrentBlockWatcher>,

    /// Whether to serve buy orders via the reverse-quote endpoint. Off by
    /// default so operators can keep the new path opt-in until they're
    /// confident in it. See [`Bitget::handle_buy_order`] for behavior.
    pub enable_buy_orders: bool,
}

pub struct BitgetCredentialsConfig {
    /// Bitget API key.
    pub api_key: String,

    /// Bitget API secret for signing requests.
    pub api_secret: String,
}

impl Bitget {
    pub fn try_new(config: Config) -> Result<Self, CreationError> {
        let client = {
            let client = reqwest::Client::builder().build()?;
            super::Client::new(client, config.block_stream)
        };

        let chain_name = dto::ChainName::new(config.chain_id);

        Ok(Self {
            client,
            endpoint: config.endpoint,
            api_key: config.credentials.api_key,
            api_secret: config.credentials.api_secret,
            partner_code: config.partner_code,
            chain_name,
            settlement_contract: config.settlement_contract,
            enable_buy_orders: config.enable_buy_orders,
        })
    }

    pub async fn swap(
        &self,
        order: &dex::Order,
        slippage: &dex::Slippage,
        tokens: &auction::Tokens,
    ) -> Result<dex::Swap, Error> {
        if order.side == order::Side::Buy && !self.enable_buy_orders {
            return Err(Error::OrderNotSupported);
        }

        let sell_decimals = tokens
            .get(&order.sell)
            .and_then(|t| t.decimals)
            .ok_or(Error::MissingDecimals)?;
        let buy_decimals = tokens
            .get(&order.buy)
            .and_then(|t| t.decimals)
            .ok_or(Error::MissingDecimals)?;

        // Set up a tracing span to make debugging of API requests easier.
        static ID: AtomicU64 = AtomicU64::new(0);
        let id = ID.fetch_add(1, atomic::Ordering::Relaxed);
        let span = tracing::trace_span!("swap", id = %id);

        match order.side {
            order::Side::Sell => {
                self.handle_sell_order(order, slippage, sell_decimals, buy_decimals)
                    .instrument(span)
                    .await
            }
            order::Side::Buy => {
                self.handle_buy_order(order, slippage, sell_decimals, buy_decimals)
                    .instrument(span)
                    .await
            }
        }
    }

    /// Handle sell orders with a single enriched swap API call.
    ///
    /// Uses `requestMod = "rich"` so `/swap` returns the quote (output
    /// amount, gas) and the swap calldata in the same response. Quoting
    /// and calldata-building share the same block, so the price the
    /// solver scores is the same price the calldata would execute at.
    async fn handle_sell_order(
        &self,
        order: &dex::Order,
        slippage: &dex::Slippage,
        sell_decimals: u8,
        buy_decimals: u8,
    ) -> Result<dex::Swap, Error> {
        let swap_request = dto::SwapRequest::from_order(
            order,
            self.chain_name,
            self.settlement_contract,
            slippage,
            sell_decimals,
        );
        let response: dto::SwapResponse = self.send_post_request(SWAP_PATH, &swap_request).await?;

        let calldata = response.swap_transaction.data;
        let contract = response.swap_transaction.to;

        // Increase gas estimate by 50% for safety margin, similar to OKX.
        let gas_limit = U256::from(response.gas_fee.gas_limit);
        let gas = gas_limit
            .checked_add(gas_limit / U256::from(2))
            .ok_or(Error::GasCalculationFailed)?;

        let output_amount = decimal_to_wei(&response.out_amount, buy_decimals, Round::Down)?;

        Ok(dex::Swap {
            calls: vec![dex::Call {
                to: contract,
                calldata,
            }],
            input: eth::Asset {
                token: order.sell,
                amount: order.amount.get(),
            },
            output: eth::Asset {
                token: order.buy,
                amount: output_amount,
            },
            allowance: dex::Allowance {
                spender: contract,
                amount: dex::Amount::new(order.amount.get()),
            },
            gas: eth::Gas(gas),
        })
    }

    /// Handle buy orders via the reverse-quote endpoint.
    ///
    /// Bitget computes the required input amount server-side using a
    /// recursive search on top of sell quotes. The response calldata
    /// enforces `minAmountOut` on chain, so the swap reverts if it
    /// underdelivers.
    ///
    /// Note that Bitget's recursion typically converges from above, so
    /// the swap usually delivers slightly more than the requested buy
    /// amount. CoW exact-out semantics still deliver the user only what
    /// they signed for, and the overshoot accrues to GPv2Settlement's
    /// internal token balance (the "buffer", reused to internalize
    /// future swaps).
    ///
    /// This path is feature-gated via `enable_buy_orders` so it can be
    /// turned off quickly if anything misbehaves on Bitget's side.
    async fn handle_buy_order(
        &self,
        order: &dex::Order,
        slippage: &dex::Slippage,
        sell_decimals: u8,
        buy_decimals: u8,
    ) -> Result<dex::Swap, Error> {
        let swap_request = dto::ReverseSwapRequest::from_order(
            order,
            self.chain_name,
            self.settlement_contract,
            slippage,
            buy_decimals,
        );
        let response: dto::ReverseSwapResponse = self
            .send_post_request(SWAP_REVERSE_PATH, &swap_request)
            .await?;

        // Bitget's reverse-quote builds an EOA-style flow: a typical
        // multi-tx response is `[approve(router, amountIn), swap(...)]`.
        // The CoW settlement contract handles its own approvals via
        // `dex::Allowance`, so we pick the actual swap tx by function
        // name and ignore everything else. Positive match on `"swap"` so
        // that any future setup tx types (`permit`, `wrap`, etc.) are
        // dropped automatically instead of silently picked up.
        let tx = response
            .txs
            .iter()
            .rev()
            .find(|tx| tx.function.eq_ignore_ascii_case("swap"))
            .ok_or(Error::NotFound)?;
        let calldata = tx.calldata.clone();
        let contract = tx.to;

        // Increase gas estimate by 50% for safety margin, similar to OKX.
        let gas_limit = U256::from(tx.gas_limit);
        let gas = gas_limit
            .checked_add(gas_limit / U256::from(2))
            .ok_or(Error::GasCalculationFailed)?;

        let input_amount = decimal_to_wei(&response.amount_in, sell_decimals, Round::Up)?;

        // Sanity check: if Bitget's own estimated output is below what we
        // asked for, the recursion under-converged and the on-chain swap
        // (which strictly enforces the requested `minAmountOut`) would
        // revert. Bail early so we don't waste a simulator roundtrip.
        // Compare the raw BigDecimals so the check doesn't depend on
        // rounding direction.
        let requested_out = wei_to_decimal(order.amount.get(), buy_decimals);
        if response.expected_amount_out < requested_out {
            return Err(Error::NotFound);
        }

        // CoW buy orders require the executed buy amount to equal the order's
        // buy amount exactly. Bitget's calldata enforces this on chain, and
        // any overshoot accrues to the settlement buffer.
        let output_amount = order.amount.get();

        Ok(dex::Swap {
            calls: vec![dex::Call {
                to: contract,
                calldata,
            }],
            input: eth::Asset {
                token: order.sell,
                amount: input_amount,
            },
            output: eth::Asset {
                token: order.buy,
                amount: output_amount,
            },
            allowance: dex::Allowance {
                spender: contract,
                amount: dex::Amount::new(input_amount),
            },
            gas: eth::Gas(gas),
        })
    }

    /// Generate HMAC-SHA256 signature for the Bitget API.
    ///
    /// The signature is computed over a JSON object with alphabetically sorted
    /// keys containing: the API path, body, API key, and timestamp.
    pub(crate) fn generate_signature(
        &self,
        api_path: &str,
        body: &str,
        timestamp: &str,
    ) -> Result<String, Error> {
        // Use `BTreeMap` for alphabetical ordering required by API (see <https://web3.bitget.com/en/docs/authentication/#signature-algorithm>).
        let mut content = BTreeMap::new();
        content.insert("apiPath", api_path);
        content.insert("body", body);
        content.insert("x-api-key", &self.api_key);
        content.insert("x-api-timestamp", timestamp);

        let content_str = serde_json::to_string(&content).map_err(|_| Error::SignRequestFailed)?;

        let mut mac = Hmac::<Sha256>::new_from_slice(self.api_secret.as_bytes())
            .map_err(|_| Error::SignRequestFailed)?;
        mac.update(content_str.as_bytes());
        let signature = mac.finalize().into_bytes();

        Ok(BASE64_STANDARD.encode(signature))
    }

    /// Bitget error handling based on `error_code`.
    ///
    /// See <https://web3.bitget.com/en/docs/authentication/error-codes/>
    fn handle_api_error(
        status: i64,
        error_code: Option<i64>,
        message: String,
    ) -> Result<(), Error> {
        if status == 0 {
            return Ok(());
        }

        Err(match error_code.unwrap_or(80000) {
            80000 // Bitget internal error; not actionable on our side, retried
                  // next auction. Treated as "no swap" so it doesn't alert.
            | 80001 // Insufficient token balance
            | 80004 // Order expired
            | 80005 // Insufficient liquidity
            | 80008 // Reverse quote did not converge
            | 80009 // Token info not found
            | 80010 // Price/gas price not found
            | 80011 // Failed to generate calldata
            | 80012 // Quote failed
            | 80014 // Order not found
            | 80020 // Quote deviation too high (output too low): no competitive route
            | 80031 // Quote failed; not in the docs yet8 as of 2026-12-22, confirmed by Bitget
            => {
                tracing::debug!(?error_code, api_message = %message, "no swap available");
                Error::NotFound
            }
            80002 // Amount below minimum
            | 80003 // Amount above maximum
            | 80006 // Illegal request
            | 80013 // Unsupported chain
            => Error::BadRequest,
            code => Error::Api { code, message },
        })
    }

    async fn send_post_request<T, U>(&self, endpoint: &str, body: &T) -> Result<U, Error>
    where
        T: serde::Serialize,
        U: serde::de::DeserializeOwned,
    {
        let url = self
            .endpoint
            .join(endpoint)
            .map_err(|_| Error::RequestBuildFailed)?;

        let body_str = serde_json::to_string(body).map_err(|_| Error::RequestBuildFailed)?;
        let timestamp = chrono::Utc::now().timestamp_millis().to_string();
        let signature_path = format!("{SIGNATURE_API_PATH}{endpoint}");
        let signature = self.generate_signature(&signature_path, &body_str, &timestamp)?;

        let request_builder = self
            .client
            .request(reqwest::Method::POST, url.clone())
            .header("Content-Type", "application/json")
            .header("Partner-Code", &self.partner_code)
            .header("x-api-key", &self.api_key)
            .header("x-api-timestamp", &timestamp)
            .header("x-api-signature", &signature)
            .body(body_str);

        let response = request_builder
            .send()
            .await
            .map_err(util::http::Error::from)?;
        let status = response.status();
        let body = response.text().await.map_err(util::http::Error::from)?;

        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(Error::RateLimited);
        }
        if !status.is_success() {
            return Err(util::http::Error::Status(status, body).into());
        }

        let response: dto::Response<U> =
            serde_json::from_str(&body).map_err(util::http::Error::from)?;

        Self::handle_api_error(
            response.status,
            response.error_code,
            response.message.unwrap_or_default(),
        )?;
        response.data.ok_or(Error::NotFound)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CreationError {
    #[error(transparent)]
    Client(#[from] reqwest::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to build the request")]
    RequestBuildFailed,
    #[error("failed to sign the request")]
    SignRequestFailed,
    #[error("calculating output gas failed")]
    GasCalculationFailed,
    #[error("unable to find a quote")]
    NotFound,
    #[error("order type is not supported")]
    OrderNotSupported,
    #[error("rate limited")]
    RateLimited,
    #[error("failed to convert amount between decimal and U256")]
    AmountConversionFailed,
    #[error("decimals are missing for the swapped tokens")]
    MissingDecimals,
    #[error("bad request")]
    BadRequest,
    #[error("api error code {code}: {message}")]
    Api { code: i64, message: String },
    #[error(transparent)]
    Http(#[from] util::http::Error),
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    fn api_error(code: i64) -> Error {
        let response: dto::Response<dto::SwapResponse> = serde_json::from_value(json!({
            "status": 1,
            "error_code": code,
            "msg": "system err",
            "data": null,
        }))
        .unwrap();
        Bitget::handle_api_error(
            response.status,
            response.error_code,
            response.message.unwrap_or_default(),
        )
        .unwrap_err()
    }

    #[test]
    fn classifies_error_codes() {
        assert!(matches!(api_error(80031), Error::NotFound));
        assert!(matches!(
            api_error(89999),
            Error::Api { code: 89999, message } if message == "system err"
        ));
    }
}
