//! Bitget swap-API adapter.
//!
//! One signed `/swap` call per quote. Its response already carries the route,
//! so building the swap takes no request. Buys are unsupported: `/swap` only
//! quotes exact-in. Fee-exempt routes also need `/signBgwSolTx` at settle
//! time.

mod dto;

use {
    super::{Error, Order, Quote, Side, Swap},
    crate::config::{BitgetConfig, Fee},
    base64::prelude::*,
    hmac::{Hmac, Mac},
    serde::{Serialize, de::DeserializeOwned},
    sha2::Sha256,
    solana_sdk::{pubkey::Pubkey, transaction::VersionedTransaction},
    std::collections::BTreeMap,
};

/// The path prefix Bitget checks signatures against, whichever proxy
/// `endpoint` points at.
const SIGNED_PATH: &str = "/bgw-pro/swapx/pro/";
const SWAP_PATH: &str = "swap";
const COSIGN_PATH: &str = "signBgwSolTx";

/// Adapter over Bitget's swap API.
pub struct Bitget {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    api_key: String,
    api_secret: String,
    partner_code: String,
    slippage_bps: u16,
    max_accounts: u16,
    fee: Fee,
}

impl Bitget {
    pub fn new(config: &BitgetConfig) -> Result<Self, Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(config.request_timeout)
                .build()?,
            endpoint: config.endpoint.clone(),
            api_key: config.api_key.clone(),
            api_secret: config.api_secret.clone(),
            partner_code: config.partner_code.clone(),
            slippage_bps: config.slippage_bps,
            max_accounts: config.max_accounts,
            fee: config.fee,
        })
    }

    /// Quote `order` for the settlement signer `taker`. `/swap` needs the
    /// taker to build the route.
    pub async fn quote(&self, order: &Order, taker: &Pubkey) -> Result<Quote, Error> {
        if order.side == Side::Buy {
            return Err(Error::OrderNotSupported);
        }
        let request =
            dto::SwapRequest::new(order, taker, self.slippage_bps, self.max_accounts, self.fee);
        self.post::<dto::SwapResponse>(SWAP_PATH, &request)
            .await
            .map(|response| response.into_quote(order))
    }

    /// Build the swap for `quote` from the route it kept.
    pub async fn swap(&self, quote: &Quote, taker: &Pubkey) -> Result<Swap, Error> {
        dto::swap(quote, taker, self.fee)
    }

    /// Add Bitget's signature to a transaction carrying a fee-exempt route.
    pub async fn cosign(
        &self,
        transaction: &VersionedTransaction,
    ) -> Result<VersionedTransaction, Error> {
        self.post::<dto::CosignResponse>(COSIGN_PATH, &dto::CosignRequest::new(transaction))
            .await?
            .into_transaction()
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        request: &impl Serialize,
    ) -> Result<T, Error> {
        let url = self
            .endpoint
            .join(path)
            .map_err(|_| Error::RequestBuildFailed)?;
        let body = serde_json::to_string(request).map_err(|_| Error::RequestBuildFailed)?;
        let timestamp = chrono::Utc::now().timestamp_millis().to_string();
        let signature = self.signature(&format!("{SIGNED_PATH}{path}"), &body, &timestamp);
        let response = self
            .client
            .post(url)
            .header("content-type", "application/json")
            .header("Partner-Code", &self.partner_code)
            .header("x-api-key", &self.api_key)
            .header("x-api-timestamp", &timestamp)
            .header("x-api-signature", signature)
            .body(body)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(Error::RateLimited);
        }
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                body,
            });
        }
        serde_json::from_str::<dto::Envelope>(&body)
            .map_err(|err| Error::BadResponse(format!("response body: {err}")))?
            .into_data()
    }

    /// Base64 HMAC-SHA256, keyed by the secret, over the signed fields as JSON
    /// with sorted keys.
    fn signature(&self, api_path: &str, body: &str, timestamp: &str) -> String {
        let content = serde_json::to_string(&BTreeMap::from([
            ("apiPath", api_path),
            ("body", body),
            ("x-api-key", self.api_key.as_str()),
            ("x-api-timestamp", timestamp),
        ]))
        .expect("a string map serializes");
        let mut mac = Hmac::<Sha256>::new_from_slice(self.api_secret.as_bytes())
            .expect("HMAC takes keys of any length");
        mac.update(content.as_bytes());
        BASE64_STANDARD.encode(mac.finalize().into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_sdk::{
            hash::Hash,
            message::{VersionedMessage, v1},
            signature::Signature,
        },
        solana_testlib::signature_results,
        std::{str::FromStr, time::Duration},
    };

    fn live_config() -> BitgetConfig {
        BitgetConfig {
            endpoint: "https://bopenapi.bgwapi.io/bgw-pro/swapx/pro/"
                .parse()
                .unwrap(),
            api_key: std::env::var("BITGET_API_KEY").unwrap(),
            api_secret: std::env::var("BITGET_API_SECRET").unwrap(),
            partner_code: "cowswap".into(),
            slippage_bps: 20,
            max_accounts: 48,
            fee: Fee::Standard,
            request_timeout: Duration::from_secs(5),
        }
    }

    /// A hung `/signBgwSolTx` fails the co-sign at the request timeout rather
    /// than holding the driver's `/cosign` open past its deadline.
    #[tokio::test]
    async fn cosign_gives_up_at_the_request_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let hung = axum::Router::new().route(
            &format!("/{COSIGN_PATH}"),
            axum::routing::post(std::future::pending::<()>),
        );
        tokio::spawn(async move { axum::serve(listener, hung).await.unwrap() });
        let bitget = Bitget::new(&BitgetConfig {
            endpoint: endpoint.parse().unwrap(),
            api_key: "key".into(),
            api_secret: "secret".into(),
            partner_code: "cowswap".into(),
            slippage_bps: 20,
            max_accounts: 48,
            fee: Fee::Exempt,
            request_timeout: Duration::from_millis(100),
        })
        .unwrap();

        // Bounded so a client without the timeout fails here instead of
        // hanging.
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            bitget.cosign(&VersionedTransaction::default()),
        )
        .await
        .expect("the request timeout fires")
        .unwrap_err();
        assert!(
            matches!(&err, Error::Http(err) if err.is_timeout()),
            "{err:?}"
        );
    }

    /// 1 USDC for wSOL, paid into the settlement's wSOL buffer.
    fn usdc_for_wsol() -> Order {
        Order {
            sell_mint: Pubkey::from_str("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v").unwrap(),
            buy_mint: Pubkey::from_str("So11111111111111111111111111111111111111112").unwrap(),
            buy_destination: Pubkey::from_str("4BAJ8YzUCw2H7CXgmCZdMG2jFLaFdGjREhxRqXma73Cv")
                .unwrap(),
            sell_amount: 1_000_000,
            buy_amount: 0,
            side: Side::Sell,
        }
    }

    /// Live Bitget API. Needs `BITGET_API_KEY` and `BITGET_API_SECRET`.
    #[tokio::test]
    #[ignore]
    async fn bitget_live_cosign() {
        let bitget = Bitget::new(&BitgetConfig {
            fee: Fee::Exempt,
            ..live_config()
        })
        .unwrap();
        let taker = Pubkey::new_unique();
        let quote = bitget.quote(&usdc_for_wsol(), &taker).await.unwrap();
        let swap = bitget.swap(&quote, &taker).await.unwrap();
        // Configured like the driver's settlement message.
        let config = v1::TransactionConfig {
            priority_fee: Some(1_000),
            compute_unit_limit: Some(400_000),
            loaded_accounts_data_size_limit: Some(64 * 1024 * 1024),
            heap_size: None,
        };
        let message = VersionedMessage::V1(
            v1::Message::try_compile_with_config(
                &taker,
                &swap.instructions,
                Hash::default(),
                config,
            )
            .unwrap(),
        );
        let transaction = VersionedTransaction {
            signatures: vec![Signature::default(); 2],
            message,
        };

        let cosigned = bitget.cosign(&transaction).await.unwrap();

        assert_eq!(cosigned.message, transaction.message);
        // The taker's slot stays empty, Bitget's is signed.
        assert_eq!(signature_results(&cosigned), [false, true]);
    }

    /// Live Bitget API. Needs `BITGET_API_KEY` and `BITGET_API_SECRET`.
    #[tokio::test]
    #[ignore]
    async fn bitget_live_sell() {
        let bitget = Bitget::new(&live_config()).unwrap();
        let order = usdc_for_wsol();
        let taker = Pubkey::new_unique();
        let quote = bitget.quote(&order, &taker).await.unwrap();
        let swap = bitget.swap(&quote, &taker).await.unwrap();

        assert_eq!(swap.in_amount, 1_000_000);
        assert!(swap.out_amount > 0);
        let transfer = swap.instructions.last().unwrap();
        assert_eq!(transfer.accounts[1].pubkey, order.buy_destination);

        let solution = crate::dto::solution::Solution::new(
            0,
            crate::dto::order::OrderUid([1; 32]),
            &order,
            swap,
        )
        .unwrap();
        serde_json::to_string(&solution).unwrap();
    }
}
