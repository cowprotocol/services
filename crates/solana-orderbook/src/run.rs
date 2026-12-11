//! Orderbook entry-point logic.

use {
    crate::infra::{
        Api,
        api::Sponsoring,
        config,
        db,
        observe as infra_observe,
        prices::NativePrices,
        quoter::Quoter,
        symbols::Symbols,
        verifier::Verifier,
    },
    clap::Parser,
    configs::database::DatabasePoolConfig,
    cow_solana_rpc::{CommitmentConfig, SolanaRPC},
    observe::metrics::{DEFAULT_METRICS_PORT, LivenessChecking, serve_metrics},
    sqlx::{Executor, PgPool, postgres::PgPoolOptions},
    std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration},
    tokio::task::JoinHandle,
};

/// Connect the read pool: the replica URL wins when configured, and every
/// connection gets the read statement timeout.
async fn read_pool(database: &DatabasePoolConfig) -> PgPool {
    let url = database.read_url.as_ref().unwrap_or(&database.write_url);
    let timeout_ms = database.statement_timeout.as_millis();
    PgPoolOptions::new()
        .max_connections(database.max_connections.get())
        .after_connect(move |conn, _meta| {
            Box::pin(async move {
                conn.execute(format!("SET statement_timeout = {timeout_ms}").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect(url.as_str())
        .await
        .expect("database connection")
}

/// Serve the metrics and probe routes on the API address with the metrics
/// port.
fn serve_probes(pool: PgPool, api_address: SocketAddr) -> JoinHandle<()> {
    let mut metrics_address = api_address;
    metrics_address.set_port(DEFAULT_METRICS_PORT);
    serve_metrics(
        Arc::new(Liveness { pool }),
        metrics_address,
        Default::default(),
        Default::default(),
    )
}

/// The chain id of Solana in the event bus subjects. Solana has none, so this
/// is the one the frontend gives it.
const SOLANA_CHAIN_ID: u64 = 1_000_000_001;

/// Fails the liveness probe when the database is unreachable.
struct Liveness {
    pool: PgPool,
}

#[async_trait::async_trait]
impl LivenessChecking for Liveness {
    async fn is_alive(&self) -> bool {
        db::ping(&self.pool).await.is_ok()
    }
}

/// The Solana orderbook command line arguments.
#[derive(Debug, Parser)]
#[command(author, version, about)]
pub struct Args {
    /// Path to the TOML configuration file.
    #[arg(long, env)]
    config: PathBuf,
}

/// The orderbook entry-point. Parses command-line arguments and runs the
/// orderbook.
pub async fn start(args: impl Iterator<Item = String>) {
    let args = Args::parse_from(args);
    run(args).await;
}

/// Runs the orderbook, blocking until the shutdown signal is received.
pub async fn run(args: Args) {
    let config = config::load(&args.config).await;

    infra_observe::init(config.observe_config());
    if let Some(event_bus) = &config.event_bus {
        observe::event_bus::init(observe::config::EventBusConfig {
            url: event_bus.url.clone(),
            stream_name: event_bus.channel.clone(),
            chain_id: SOLANA_CHAIN_ID,
        })
        .await;
    }

    let version = observe::version::git_version();
    // Secrets stay out of the log through the config types' redacting Debug
    // impls.
    tracing::info!(%version, ?config, "running solana orderbook");

    let pool = read_pool(&config.database).await;
    let metrics = serve_probes(pool.clone(), config.http.bind_address);

    let shutdown_token = tokio_util::sync::CancellationToken::new();
    let sponsoring = config.sponsoring.as_ref().map(|sponsoring| {
        let rpc = config
            .rpc
            .as_ref()
            .expect("the [sponsoring] section requires the [rpc] section");
        Sponsoring {
            funder: sponsoring.funder,
            settlement_program: sponsoring.settlement_program,
            rpc: SolanaRPC::new_with_timeout_and_commitment(
                &rpc.endpoint,
                rpc.request_timeout,
                CommitmentConfig::confirmed(),
                "sponsoring",
            ),
            max_priority_fee_lamports: sponsoring.max_priority_fee_lamports,
            mints: solana_token::MintVerdicts::default(),
            blockhash_catch_up: Duration::from_secs(2),
            refuse_unfunded_orders: sponsoring.refuse_unfunded_orders,
        }
    });
    let verifier = config.quote_verification.as_ref().map(|verification| {
        let rpc = config
            .rpc
            .as_ref()
            .expect("the [quote-verification] section requires the [rpc] section");
        let client = |endpoint, component| {
            SolanaRPC::new_with_timeout_and_commitment(
                endpoint,
                rpc.request_timeout,
                CommitmentConfig::confirmed(),
                component,
            )
        };
        Verifier::new(
            client(&rpc.endpoint, "verification"),
            client(&verification.bundle_endpoint, "verification_bundle"),
            verification
                .holders_endpoint
                .as_ref()
                .map(|endpoint| client(endpoint, "verification_holders")),
            verification.settlement_program,
            verification.quote_inaccuracy_limit,
            verification.mode,
        )
    });
    let symbols = config.rpc.as_ref().map(|rpc| {
        Symbols::new(SolanaRPC::new_with_timeout_and_commitment(
            &rpc.endpoint,
            rpc.request_timeout,
            CommitmentConfig::confirmed(),
            "symbols",
        ))
    });
    let api = Api {
        addr: config.http.bind_address,
        pool,
        quoter: Quoter::new(config.quoting.drivers.clone(), config.quoting.timeout),
        prices: NativePrices::new(config.quoting.autopilot.clone(), config.quoting.timeout),
        validation: config.quoting.validation(),
        quote_expiry: config.quoting.quote_expiry,
        fast_results_required: config.quoting.fast_results_required,
        volume_fee: config.volume_fee,
        sponsoring,
        verifier,
        symbols,
        app_data_size_limit: config.app_data_size_limit,
        banned_users: Arc::new(banned_users::Users::new(config.banned_users)),
        on_chain_quote_interval: config
            .on_chain_quotes
            .as_ref()
            .map(|quotes| quotes.poll_interval),
    };
    let (listener, _addr) = api.bind().await.expect("failed to bind HTTP server");
    let serve = api.serve(listener, shutdown_token.clone());

    futures::pin_mut!(serve);
    tokio::select! {
        result = &mut serve => panic!("serve task exited: {result:?}"),
        result = metrics => panic!("metrics server exited: {result:?}"),
        _ = observe::shutdown::shutdown_signal() => {
            tracing::info!("Gracefully shutting down API");
            shutdown_token.cancel();
            match tokio::time::timeout(Duration::from_secs(20), serve).await {
                Ok(inner) => inner.expect("API failed during shutdown"),
                Err(_) => panic!("API shutdown exceeded timeout"),
            }
        }
    }
}
