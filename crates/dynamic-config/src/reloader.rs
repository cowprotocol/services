use {
    crate::source::Reader,
    anyhow::{Context, Result, ensure},
    configs::dynamic::{AllowList, DynamicConfig, merge},
    std::{sync::Arc, time::Duration},
    tokio::{sync::watch, time::MissedTickBehavior},
    toml::Table,
};

/// A read of the override that takes longer has failed. The service waits for
/// the first read before it starts, so this also bounds how long a source that
/// hangs delays the start.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads the override now and then every `poll-interval`. The returned channel
/// holds the configuration to run with: the static configuration `base` with
/// the override applied, as `render` turns it into `C`.
///
/// `C` is the configuration the service runs with. `render` builds it from
/// parsed TOML, for example `Configuration::from_table` for the orderbook, and
/// fails if that TOML is not a valid configuration.
///
/// The configuration follows the override as it is read. While none is
/// published, or it cannot be read, the static configuration applies, as with
/// an empty override. An override that is rejected leaves the configuration as
/// it is.
///
/// # Errors
///
/// The source cannot be opened, or `render` fails for the static
/// configuration.
pub async fn spawn<C>(
    config: &DynamicConfig,
    base: Table,
    render: impl Fn(Table) -> Result<C> + Send + Sync + 'static,
) -> Result<watch::Receiver<Arc<C>>>
where
    C: Send + Sync + 'static,
{
    let mut reloader = Reloader::new(config, base, render).await?;
    reloader.update().await;
    let receiver = reloader.sender.subscribe();
    let poll_interval = config.poll_interval;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(poll_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // the first tick completes immediately
        interval.tick().await;
        loop {
            interval.tick().await;
            reloader.update().await;
        }
    });
    Ok(receiver)
}

/// Follows the override of a service that runs with the configuration `C`.
struct Reloader<C> {
    source: Reader,
    allowed: AllowList,
    /// The static configuration, as parsed TOML.
    base: Table,
    /// Builds the configuration the service runs with from parsed TOML: the
    /// static configuration, with or without an override merged into it.
    render: Box<dyn Fn(Table) -> Result<C> + Send + Sync>,
    /// `base`, rendered.
    static_config: Arc<C>,
    /// The override the published configuration was rendered with. Empty while
    /// the static configuration applies.
    applied: Table,
    sender: watch::Sender<Arc<C>>,
    metrics: &'static Metrics,
}

impl<C> Reloader<C> {
    async fn new(
        config: &DynamicConfig,
        base: Table,
        render: impl Fn(Table) -> Result<C> + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(!config.poll_interval.is_zero(), "poll-interval is zero");
        let static_config =
            Arc::new(render(base.clone()).context("could not render the static configuration")?);
        Ok(Self {
            source: Reader::open(&config.source).await?,
            allowed: config.allowed_paths.clone(),
            base,
            render: Box::new(render),
            sender: watch::Sender::new(static_config.clone()),
            static_config,
            applied: Table::new(),
            metrics: Metrics::instance(observe::metrics::get_storage_registry()).unwrap(),
        })
    }

    /// Reads the override once and publishes the configuration if the override
    /// changes it.
    async fn update(&mut self) {
        let read = tokio::time::timeout(READ_TIMEOUT, self.source.read())
            .await
            .context("timed out")
            .and_then(|read| read);
        let reload = match read {
            Ok(Some(document)) => self.apply(&document).unwrap_or_else(|err| {
                tracing::warn!(?err, "rejected the configuration override");
                Reload::Rejected
            }),
            Ok(None) => {
                tracing::debug!("no configuration override is published");
                self.reset();
                Reload::Absent
            }
            Err(err) => {
                tracing::warn!(?err, "could not read the configuration override");
                self.reset();
                Reload::Unreadable
            }
        };
        self.metrics
            .reloads
            .with_label_values(&[reload.label()])
            .inc();
    }

    /// Goes back to the static configuration.
    fn reset(&mut self) {
        if self.applied.is_empty() {
            return;
        }
        tracing::warn!("dropped the configuration override, back to the static configuration");
        self.applied = Table::new();
        self.metrics.overridden_settings.set(0);
        self.sender.send_replace(self.static_config.clone());
    }

    /// Applies the override in `document` unless it is the applied one.
    fn apply(&mut self, document: &str) -> Result<Reload> {
        let overrides: Table = toml::from_str(document).context("not valid TOML")?;
        if overrides == self.applied {
            return Ok(Reload::Unchanged);
        }

        let merged = merge(&self.base, &overrides, &self.allowed)?;
        let config = (self.render)(merged.config)
            .context("the configuration is not valid with the override")?;
        let settings: Vec<_> = merged
            .settings
            .iter()
            .map(|(path, value)| format!("{path} = {value}"))
            .collect();
        let skipped: Vec<_> = merged.unknown.iter().map(ToString::to_string).collect();
        tracing::info!(?settings, ?skipped, "applying a configuration override");
        self.applied = overrides;
        self.metrics
            .overridden_settings
            .set(merged.settings.len().try_into().unwrap_or(u64::MAX));
        self.sender.send_replace(Arc::new(config));
        Ok(Reload::Applied)
    }
}

/// What came of a read of the override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reload {
    /// The override changed the configuration.
    Applied,
    /// The override is the applied one.
    Unchanged,
    /// The override is rejected. The configuration stays as it is.
    Rejected,
    /// No override is published. The static configuration applies.
    Absent,
    /// The override cannot be read. The static configuration applies.
    Unreadable,
}

impl Reload {
    /// The label of the reload in the metrics.
    fn label(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Unchanged => "unchanged",
            Self::Rejected => "rejected",
            Self::Absent => "absent",
            Self::Unreadable => "unreadable",
        }
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "dynamic_config")]
struct Metrics {
    /// Reads of the configuration override, by what came of them.
    #[metric(labels("result"))]
    reloads: prometheus::IntCounterVec,

    /// Settings that the applied configuration override sets. 0 while the
    /// static configuration applies.
    overridden_settings: prometheus::core::GenericGauge<prometheus::core::AtomicU64>,
}

#[cfg(test)]
mod tests {
    use {super::*, configs::dynamic::Source, serde::Deserialize};

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Config {
        limit: u32,
        mode: String,
    }

    const BASE: &str = r#"
        limit = 1
        mode = "static"
    "#;

    struct Setup {
        directory: tempfile::TempDir,
        reloader: Reloader<Config>,
        config: watch::Receiver<Arc<Config>>,
    }

    impl Setup {
        /// Only `limit` may be changed.
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let config = DynamicConfig {
                source: Source::File(directory.path().join("override.toml")),
                poll_interval: Duration::from_mins(1),
                allowed_paths: AllowList::from(["limit"]),
            };
            let reloader = Reloader::new(&config, toml::from_str(BASE).unwrap(), |table| {
                Ok(table.try_into()?)
            })
            .await
            .unwrap();
            Self {
                config: reloader.sender.subscribe(),
                reloader,
                directory,
            }
        }

        /// Publishes `document` as the override and reads it.
        async fn publish(&mut self, document: &str) {
            std::fs::write(self.directory.path().join("override.toml"), document).unwrap();
            self.reloader.update().await;
        }

        fn limit(&self) -> u32 {
            self.config.borrow().limit
        }
    }

    #[tokio::test]
    async fn the_static_configuration_applies_without_an_override() {
        let mut setup = Setup::new().await;
        setup.reloader.update().await;
        assert_eq!(
            **setup.config.borrow(),
            Config {
                limit: 1,
                mode: "static".to_string()
            }
        );
        assert!(!setup.config.has_changed().unwrap());

        setup.publish("").await;
        assert!(!setup.config.has_changed().unwrap());
    }

    #[tokio::test]
    async fn applies_an_override_and_the_one_that_replaces_it() {
        let mut setup = Setup::new().await;
        setup.publish("limit = 5").await;
        assert_eq!(
            **setup.config.borrow_and_update(),
            Config {
                limit: 5,
                mode: "static".to_string()
            }
        );

        setup.publish("limit = 7").await;
        assert_eq!(setup.limit(), 7);

        setup.publish("").await;
        assert_eq!(setup.limit(), 1);
    }

    #[tokio::test]
    async fn rejects_an_override_and_keeps_the_applied_one() {
        let documents = [
            // not allowed
            "mode = \"dynamic\"",
            "limit = 9\nmode = \"dynamic\"",
            // does not render
            "limit = \"many\"",
            "not toml",
        ];
        for document in documents {
            let mut setup = Setup::new().await;
            setup.publish(document).await;
            assert_eq!(setup.limit(), 1, "{document}");

            setup.publish("limit = 5").await;
            setup.publish(document).await;
            assert_eq!(setup.limit(), 5, "{document}");
        }
    }

    #[tokio::test]
    async fn the_static_configuration_applies_while_no_override_is_published() {
        let mut setup = Setup::new().await;
        setup.publish("limit = 5").await;
        std::fs::remove_file(setup.directory.path().join("override.toml")).unwrap();

        setup.reloader.update().await;
        assert_eq!(setup.limit(), 1);
        assert!(setup.reloader.applied.is_empty());

        setup.publish("limit = 5").await;
        assert_eq!(setup.limit(), 5);
    }

    #[tokio::test]
    async fn publishing_the_same_override_again_changes_nothing() {
        let mut setup = Setup::new().await;
        setup.publish("limit = 5").await;
        setup.config.borrow_and_update();

        setup.publish("limit = 5").await;
        assert!(!setup.config.has_changed().unwrap());
        assert_eq!(setup.limit(), 5);
    }

    #[tokio::test]
    async fn needs_a_static_configuration_that_renders() {
        let config = DynamicConfig {
            source: Source::File("override.toml".into()),
            poll_interval: Duration::from_mins(1),
            allowed_paths: AllowList::default(),
        };
        let render = |table: Table| Ok(table.try_into::<Config>()?);
        assert!(
            Reloader::new(&config, toml::from_str("limit = 1").unwrap(), render)
                .await
                .is_err()
        );
    }
}
