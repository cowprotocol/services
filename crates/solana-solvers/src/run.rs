//! Binary entry: parse args, initialize observability, dispatch to the engine.

use {
    crate::{
        api::Api,
        cli::{Args, Command},
        config,
        dex,
        domain::solver::Solver,
    },
    clap::Parser,
    std::sync::Arc,
};

/// Parse args and run the selected solver engine until shutdown.
pub async fn start(args: impl IntoIterator<Item = String>) {
    observe::panic_hook::install();
    let args = Args::parse_from(args);

    let obs_config = observe::Config::new(
        &args.log,
        Some(tracing::Level::ERROR),
        args.use_json_logs,
        None,
    );
    observe::tracing::init::initialize_reentrant(&obs_config);
    tracing::info!(version = %observe::version::git_version(), "running solana-solvers with {args:#?}");

    let solver = match args.command {
        Command::Jupiter { config: path } => {
            let config = config::load::<config::JupiterConfig>(&path).await;
            let jupiter = dex::jupiter::Jupiter::new(&config.dex)
                .unwrap_or_else(|err| panic!("build jupiter dex: {err}"));
            Solver::new(
                dex::Dex::Jupiter(jupiter),
                config.concurrent_requests,
                config.rate_limiting(),
                config.max_batch_size,
                config.min_order_value_lamports,
            )
        }
        Command::Bitget { config: path } => {
            let config = config::load::<config::BitgetConfig>(&path).await;
            let bitget = dex::bitget::Bitget::new(&config.dex)
                .unwrap_or_else(|err| panic!("build bitget dex: {err}"));
            Solver::new(
                dex::Dex::Bitget(bitget),
                config.concurrent_requests,
                config.rate_limiting(),
                config.max_batch_size,
                config.min_order_value_lamports,
            )
        }
    };
    let api = Api {
        addr: args.addr,
        solver: Arc::new(solver),
    };
    let (listener, _addr) = api
        .bind()
        .await
        .unwrap_or_else(|err| panic!("bind solana-solvers: {err}"));
    if let Err(err) = api
        .serve(listener, observe::shutdown::shutdown_signal())
        .await
    {
        tracing::error!(?err, "server error");
    }
}
