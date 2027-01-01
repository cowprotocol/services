use {
    crate::ethereum::Ethereum,
    alloy_primitives::TxKind,
    alloy_rpc_types::{TransactionRequest, state::StateOverride},
    anyhow::{Result, anyhow},
    configs::simulator::TenderlyConfig,
    eth_domain_types::{AccessList, BlockNo, Gas},
    http_client::HttpClientFactory,
    prometheus::IntGaugeVec,
    reqwest::header::HeaderValue,
    thiserror::Error,
    url::Url,
};

pub mod dto;

const API_URL: &str = "https://api.tenderly.co/api";
const DASHBOARD_URL: &str = "https://dashboard.tenderly.co";
// We want the string to be printed together with a simulation so we
// don't care that it's not used for anything else.
#[derive(Debug)]
pub struct SimulationId(#[allow(dead_code, reason = "intended for Debug implementation")] String);

#[derive(Debug, Clone)]
pub struct Tenderly {
    api: TenderlyApi,
    eth: Ethereum,
    save: bool,
    save_if_fails: bool,
}

#[derive(Debug, Clone)]
pub struct TenderlyApi {
    /// Base URL for the Tenderly API project, e.g.
    /// `https://api.tenderly.co/api/v1/account/{user}/project/{project}`
    api_base: Url,
    client: reqwest::Client,
    dashboard: Url,
}

#[async_trait::async_trait]
pub trait Api: Send + Sync + 'static {
    async fn simulate(&self, request: dto::Request) -> Result<dto::Response>;

    /// Submits a simulation, shares it, and returns the shared Tenderly URL.
    async fn simulate_and_share(&self, request: dto::Request) -> Result<String>;
}

impl Tenderly {
    pub fn new(config: &TenderlyConfig, eth: Ethereum, http_factory: &HttpClientFactory) -> Self {
        Self {
            api: TenderlyApi::new(config, http_factory),
            eth,
            save_if_fails: config.save_if_fails,
            save: config.save,
        }
    }

    pub async fn simulate<T>(
        &self,
        tx: T,
        block: BlockNo,
        overrides: Option<StateOverride>,
        generate_access_list: GenerateAccessList,
    ) -> Result<Simulation, Error>
    where
        T: Into<TransactionRequest>,
    {
        let tx = tx.into();
        let request = dto::Request {
            generate_access_list: match generate_access_list {
                GenerateAccessList::Yes => Some(true),
                GenerateAccessList::No => None,
            },
            save_if_fails: self.save_if_fails.then_some(true),
            save: self.save.then_some(true),
            ..prepare_request(
                self.eth.chain().id().to_string(),
                &tx,
                overrides.unwrap_or_default(),
                block,
                None,
            )?
        };

        Ok(self
            .api
            .simulate(request)
            .await
            .map_err(|err| Error::Other(anyhow!(err)))?
            .into())
    }
}

impl TenderlyApi {
    pub fn new(
        config: &configs::simulator::TenderlyConfig,
        http_factory: &HttpClientFactory,
    ) -> Self {
        let mut headers = reqwest::header::HeaderMap::new();
        let mut api_key =
            HeaderValue::from_str(&config.api_key).expect("api key is correct header value");
        api_key.set_sensitive(true);
        headers.insert("x-access-key", api_key);

        headers.insert(reqwest::header::ACCEPT, "application/json".parse().unwrap());
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        Self {
            api_base: Url::parse(&format!(
                "{url}/v1/account/{user}/project/{project}/",
                url = config
                    .url
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| API_URL.to_owned()),
                user = config.user,
                project = config.project
            ))
            .expect("api url is valid Url"),
            dashboard: config
                .dashboard
                .clone()
                .unwrap_or_else(|| DASHBOARD_URL.parse().expect("dashboard url is valid Url")),
            client: http_factory.configure(|builder| builder.default_headers(headers)),
        }
    }

    pub fn new_instrumented(
        name: String,
        config: &configs::simulator::TenderlyConfig,
        http_factory: &HttpClientFactory,
    ) -> Instrumented {
        Instrumented {
            inner: Self::new(config, http_factory),
            name,
        }
    }
}

#[async_trait::async_trait]
impl Api for TenderlyApi {
    async fn simulate(&self, request: dto::Request) -> Result<dto::Response> {
        let body = serde_json::to_string(&request).map_err(|err| Error::Other(anyhow!(err)))?;

        let simulate_url = crate::utils::join_url(&self.api_base, "simulate");
        let response = self.client.post(simulate_url).body(body).send().await?;

        let ok = response.error_for_status_ref().map(|_| ());
        let status = response.status();
        let body = response.text().await?;
        // NOTE: Turn these logs on at your own risk... The Tenderly response
        // objects are huge (order of ~3M).
        tracing::trace!(status =% status.as_u16(), %body, "simulated");

        ok?;

        Ok(serde_json::from_str::<dto::Response>(&body)?)
    }

    async fn simulate_and_share(&self, request: dto::Request) -> Result<String> {
        let response = self.simulate(request).await?;
        let id = &response.simulation.id;
        self.share_simulation(id).await?;
        Ok(shared_simulation_url(&self.dashboard, id))
    }
}

impl TenderlyApi {
    async fn share_simulation(&self, id: &str) -> Result<()> {
        let url = crate::utils::join_url(&self.api_base, &format!("simulations/{id}/share"));
        self.client.post(url).send().await?.error_for_status()?;
        Ok(())
    }
}

fn shared_simulation_url(dashboard: &Url, id: &str) -> String {
    crate::utils::join_url(dashboard, &format!("shared/simulation/{id}")).to_string()
}

/// `block_timestamp` is the timestamp of `block`, if known. See
/// [`dto::Request::block_header`].
pub fn prepare_request(
    chain_id: String,
    tx: &TransactionRequest,
    overrides: StateOverride,
    block: BlockNo,
    block_timestamp: Option<u64>,
) -> Result<dto::Request, Error> {
    Ok(dto::Request {
        // By default, tenderly simulates the given transaction as if it
        // happened somewhere in the given block number, while nodes simulate
        // the transaction as if it happened at the very end of the given block.
        // This could be achieved in tenderly with `transaction_index: -1` but
        // this is extremely costly to simulate which is why we craft the
        // request to simulate the tx on the very first index of the **next**
        // block. In practice the difference will be that tenderly's simulation
        // will already use the block number of the **next** block that would be
        // mined which is arguably more correct than the original simulation.
        // The same goes for the timestamp unless `block_timestamp` is set.
        block_number: Some(block.0 + 1),
        transaction_index: Some(0),
        network_id: chain_id,
        from: tx.from.unwrap_or_default(),
        to: tx.to.and_then(TxKind::into_to).unwrap_or_default(),
        input: tx.input.clone().into_input().unwrap_or_default().to_vec(),
        gas: tx.gas,
        gas_price: tx
            .gas_price
            .map(TryInto::try_into)
            .map(|gas_price| gas_price.unwrap()),
        value: tx.value,
        simulation_type: Some(dto::SimulationType::Full),
        state_objects: Some(
            overrides
                .into_iter()
                .map(|(key, value)| Ok((key, value.try_into()?)))
                .collect::<Result<_>>()?,
        ),
        access_list: tx.access_list.as_ref().map(Into::into),
        block_header: block_timestamp.map(dto::BlockHeader::with_timestamp),
        ..Default::default()
    })
}

/// Logs a command that replays the simulation on any service implementing
/// Tenderly's simulation API.
pub fn log_simulation_command(
    chain_id: u64,
    tx: &TransactionRequest,
    overrides: StateOverride,
    block: BlockNo,
    block_timestamp: Option<u64>,
) -> Result<()> {
    let request = dto::Request {
        save: Some(true),
        save_if_fails: Some(true),
        ..prepare_request(chain_id.to_string(), tx, overrides, block, block_timestamp)?
    };
    tracing::debug!("{}", simulation_command(&request)?);
    Ok(())
}

/// Debugging tools find the request in the logs by the leading text and the
/// `--data '<request>' https:` part.
fn simulation_command(request: &dto::Request) -> Result<String> {
    let body = serde_json::to_string(request)?;
    Ok(format!(
        "resimulate by setting TENDERLY_API_KEY and TENDERLY_API_BASE (e.g. \
         api.tenderly.co/api/v1/account/<user>/project/<project>) environment variables and \
         running: curl -X POST -H \"X-ACCESS-KEY: $TENDERLY_API_KEY\" -H \"Content-Type: \
         application/json\" --data '{body}' https://$TENDERLY_API_BASE/simulate | jq -r \
         \".simulation.id\""
    ))
}

#[derive(Debug)]
pub struct Simulation {
    pub id: SimulationId,
    pub gas: Gas,
    pub access_list: AccessList,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GenerateAccessList {
    Yes,
    No,
}

impl From<dto::Response> for Simulation {
    fn from(value: dto::Response) -> Self {
        Simulation {
            id: SimulationId(value.simulation.id),
            gas: value.transaction.gas_used.into(),
            access_list: value.generated_access_list.unwrap_or_default().into(),
        }
    }
}

/// Instrumented Tenderly HTTP API.
pub struct Instrumented {
    inner: TenderlyApi,
    name: String,
}

#[async_trait::async_trait]
impl Api for Instrumented {
    async fn simulate(&self, simulation: dto::Request) -> Result<dto::Response> {
        let result = self.inner.simulate(simulation).await;

        Metrics::get()
            .tenderly_simulations
            .with_label_values(&[
                self.name.as_str(),
                match &result {
                    Ok(_) => "ok",
                    Err(_) => "err",
                },
            ])
            .inc();

        result
    }

    async fn simulate_and_share(&self, request: dto::Request) -> Result<String> {
        self.inner.simulate_and_share(request).await
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Tenderly simulations.
    #[metric(labels("name", "result"))]
    tenderly_simulations: IntGaugeVec,
}

impl Metrics {
    fn get() -> &'static Metrics {
        Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
    }
}

#[derive(Debug, Error)]
#[error("tenderly error")]
pub enum Error {
    Http(#[from] reqwest::Error),
    Revert(SimulationId),
    Other(#[from] anyhow::Error),
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::Address, alloy_rpc_types::state::AccountOverride};

    #[test]
    fn shared_links_point_to_configured_dashboard() {
        for dashboard in ["https://txlab.example.com", "https://txlab.example.com/"] {
            assert_eq!(
                shared_simulation_url(&dashboard.parse().unwrap(), "some-id"),
                "https://txlab.example.com/shared/simulation/some-id"
            );
        }
    }

    #[test]
    fn simulation_command_contains_replayable_request() {
        let account = Address::repeat_byte(1);
        let overrides = StateOverride::from_iter([(
            account,
            AccountOverride {
                nonce: Some(1),
                balance: Some(alloy_primitives::U256::ONE),
                ..Default::default()
            },
        )]);
        let request = prepare_request(
            "1".into(),
            &Default::default(),
            overrides,
            10.into(),
            Some(255),
        )
        .unwrap();

        let command = simulation_command(&request).unwrap();
        assert!(command.starts_with("resimulate by setting TENDERLY_API_KEY"));
        let (_, data) = command.split_once("--data '").unwrap();
        let (body, _) = data.split_once("' https:").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["block_number"], 11);
        // the simulation runs with the timestamp of block 10
        assert_eq!(
            parsed["block_header"],
            serde_json::json!({ "timestamp": "0xff" })
        );
        assert_eq!(
            parsed["state_objects"][format!("{account:?}")],
            serde_json::json!({ "nonce": 1, "balance": "0x1" })
        );
    }
}
