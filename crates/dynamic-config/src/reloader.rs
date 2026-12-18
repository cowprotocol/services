use {
    crate::source::Reader,
    anyhow::{Context, Result, ensure},
    configs::dynamic::{AllowList, DynamicConfig, merge},
    std::{
        collections::HashSet,
        sync::{Arc, Mutex},
        time::Duration,
    },
    tokio::{sync::watch, time::MissedTickBehavior},
    toml::Table,
    tracing::Instrument,
};

/// A read of the override that takes longer has failed. The service waits for
/// the first read before it starts, so this also bounds how long a source that
/// hangs delays the start.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads each override now and then every its `poll-interval`. The returned
/// channel holds the configuration to run with: the static configuration
/// `base` with the overrides applied in the order of `configs`, as `render`
/// turns it into `C`. Where two overrides set the same setting, the later one
/// wins.
///
/// `C` is the configuration the service runs with. `render` builds it from
/// parsed TOML, for example `Configuration::from_table` for the orderbook, and
/// fails if that TOML is not a valid configuration.
///
/// The configuration follows each override as it is read. While one is not
/// published, or cannot be read, the configuration is rendered without it, as
/// with an empty override. An override that does not render with the static
/// configuration on its own is rejected and leaves the configuration as it is.
/// The configuration is rendered with the latest version of every override
/// that is not rejected, and stays as it is while those do not render together.
///
/// # Errors
///
/// Two overrides have the same name, a source cannot be opened, or `render`
/// fails for the static configuration.
pub async fn spawn<C>(
    configs: &[DynamicConfig],
    base: Table,
    render: impl Fn(Table) -> Result<C> + Send + Sync + 'static,
) -> Result<watch::Receiver<Arc<C>>>
where
    C: Send + Sync + 'static,
{
    let mut names = HashSet::new();
    for config in configs {
        ensure!(
            names.insert(&config.name),
            "two overrides are named {}",
            config.name
        );
        ensure!(
            !config.poll_interval.is_zero(),
            "the poll-interval of {} is zero",
            config.name
        );
    }
    let reloader = Arc::new(Mutex::new(Reloader::new(configs, base, render)?));
    let receiver = reloader.lock().unwrap().sender.subscribe();
    for (index, config) in configs.iter().enumerate() {
        let source = Reader::open(&config.source).await?;
        let span = tracing::info_span!("dynamic_config", name = %config.name);
        read(&reloader, index, &source)
            .instrument(span.clone())
            .await;
        let reloader = reloader.clone();
        let poll_interval = config.poll_interval;
        let follow = async move {
            let mut interval = tokio::time::interval(poll_interval);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // the first tick completes immediately
            interval.tick().await;
            loop {
                interval.tick().await;
                read(&reloader, index, &source).await;
            }
        };
        tokio::spawn(follow.instrument(span));
    }
    Ok(receiver)
}

/// Reads override `index` from `source` once and applies what it reads.
async fn read<C>(reloader: &Mutex<Reloader<C>>, index: usize, source: &Reader) {
    let read = tokio::time::timeout(READ_TIMEOUT, source.read())
        .await
        .context("timed out")
        .and_then(|read| read);
    reloader.lock().unwrap().update(index, read);
}

/// Follows the overrides of a service that runs with the configuration `C`.
struct Reloader<C> {
    /// The static configuration, as parsed TOML.
    base: Table,
    /// The overrides, in the order they are applied.
    overrides: Vec<Override>,
    /// Builds the configuration the service runs with from parsed TOML: the
    /// static configuration, with or without overrides merged into it.
    render: Box<dyn Fn(Table) -> Result<C> + Send + Sync>,
    sender: watch::Sender<Arc<C>>,
    metrics: &'static Metrics,
}

/// An override and its latest version.
struct Override {
    name: String,
    allowed: AllowList,
    /// The latest version that was read and not rejected. Empty while none is
    /// published. The published configuration may lag behind it.
    document: Table,
}

impl<C> Reloader<C> {
    fn new(
        configs: &[DynamicConfig],
        base: Table,
        render: impl Fn(Table) -> Result<C> + Send + Sync + 'static,
    ) -> Result<Self> {
        let static_config =
            render(base.clone()).context("could not render the static configuration")?;
        let overrides = configs
            .iter()
            .map(|config| Override {
                name: config.name.clone(),
                allowed: config.allowed_paths.clone(),
                document: Table::new(),
            })
            .collect();
        Ok(Self {
            base,
            overrides,
            render: Box::new(render),
            sender: watch::Sender::new(Arc::new(static_config)),
            metrics: Metrics::instance(observe::metrics::get_storage_registry()).unwrap(),
        })
    }

    /// Publishes the configuration if what a read of override `index` gave
    /// changes it.
    fn update(&mut self, index: usize, read: Result<Option<String>>) {
        let reload = match read {
            Ok(Some(document)) => self.apply(index, &document).unwrap_or_else(|err| {
                tracing::warn!(?err, "rejected the configuration override");
                Reload::Rejected
            }),
            Ok(None) => {
                tracing::debug!("no configuration override is published");
                self.reset(index);
                Reload::Absent
            }
            Err(err) => {
                tracing::warn!(?err, "could not read the configuration override");
                self.reset(index);
                Reload::Unreadable
            }
        };
        self.metrics
            .reloads
            .with_label_values(&[&self.overrides[index].name, reload.label()])
            .inc();
    }

    /// Renders the configuration without override `index`.
    fn reset(&mut self, index: usize) {
        if self.overrides[index].document.is_empty() {
            return;
        }
        self.overrides[index].document = Table::new();
        match self.publish() {
            Ok(_) => tracing::warn!("dropped the configuration override"),
            Err(err) => tracing::error!(
                ?err,
                "dropped the configuration override, but the others do not render without it"
            ),
        }
    }

    /// Takes `document` as the latest version of override `index` unless it
    /// is that already, and publishes the configuration if the overrides
    /// render together.
    fn apply(&mut self, index: usize, document: &str) -> Result<Reload> {
        let document: Table = toml::from_str(document).map_err(parse_error)?;
        let entry = &self.overrides[index];
        if document == entry.document {
            return Ok(Reload::Unchanged);
        }
        // On its own first, so that an override applied after it cannot hide
        // a setting it gets wrong.
        let merged = merge(&self.base, &document, &entry.allowed)?;
        (self.render)(merged.config).context("the configuration is not valid with the override")?;
        self.overrides[index].document = document;
        let settings: Vec<_> = merged
            .settings
            .iter()
            .map(|(path, value)| format!("{path} = {value}"))
            .collect();
        let skipped: Vec<_> = merged.unknown.iter().map(ToString::to_string).collect();
        if let Err(err) = self.publish() {
            tracing::warn!(
                ?err,
                ?settings,
                ?skipped,
                "the configuration override does not render with the others yet"
            );
            return Ok(Reload::Pending);
        }
        tracing::info!(?settings, ?skipped, "applying a configuration override");
        Ok(Reload::Applied)
    }

    /// Publishes the configuration rendered with the latest version of every
    /// override. Nothing changes if it cannot be rendered.
    fn publish(&mut self) -> Result<()> {
        let mut config = self.base.clone();
        let mut settings = Vec::with_capacity(self.overrides.len());
        for entry in &self.overrides {
            let merged = merge(&config, &entry.document, &entry.allowed)
                .with_context(|| format!("could not merge {}", entry.name))?;
            config = merged.config;
            settings.push(merged.settings.len());
        }
        let config =
            (self.render)(config).context("the configuration is not valid with the overrides")?;
        for (entry, settings) in self.overrides.iter().zip(settings) {
            self.metrics
                .overridden_settings
                .with_label_values(&[&entry.name])
                .set(settings.try_into().unwrap_or(u64::MAX));
        }
        self.sender.send_replace(Arc::new(config));
        Ok(())
    }
}

/// Why an override is not valid TOML. The parser's error quotes the document,
/// which may hold secrets, so it is only given with `TOML_TRACE_ERROR=1`, as
/// for the static configuration.
fn parse_error(err: toml::de::Error) -> anyhow::Error {
    if std::env::var("TOML_TRACE_ERROR").is_ok_and(|value| value == "1") {
        return anyhow::anyhow!("not valid TOML: {err}");
    }
    anyhow::anyhow!(
        "not valid TOML: {} at bytes {:?}. Set TOML_TRACE_ERROR=1 to log the error, which may \
         leak secrets.",
        err.message(),
        err.span(),
    )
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
    /// The override is taken, but does not render with the others. The
    /// configuration stays as it is until they change.
    Pending,
    /// No override is published. The configuration is rendered without it.
    Absent,
    /// The override cannot be read. The configuration is rendered without it.
    Unreadable,
}

impl Reload {
    /// The label of the reload in the metrics.
    fn label(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Unchanged => "unchanged",
            Self::Rejected => "rejected",
            Self::Pending => "pending",
            Self::Absent => "absent",
            Self::Unreadable => "unreadable",
        }
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "dynamic_config")]
struct Metrics {
    /// Reads of each configuration override, by what came of them.
    #[metric(labels("name", "result"))]
    reloads: prometheus::IntCounterVec,

    /// Settings that each applied configuration override sets. 0 while it is
    /// not applied.
    #[metric(labels("name"))]
    overridden_settings: prometheus::core::GenericGaugeVec<prometheus::core::AtomicU64>,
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
        source: Reader,
        reloader: Reloader<Config>,
        config: watch::Receiver<Arc<Config>>,
    }

    impl Setup {
        /// Only `limit` may be changed.
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let config = DynamicConfig {
                name: "test".to_string(),
                source: Source::File(directory.path().join("override.toml")),
                poll_interval: Duration::from_mins(1),
                allowed_paths: AllowList::from(["limit"]),
            };
            let source = Reader::open(&config.source).await.unwrap();
            let reloader = Reloader::new(&[config], toml::from_str(BASE).unwrap(), |table| {
                Ok(table.try_into()?)
            })
            .unwrap();
            Self {
                config: reloader.sender.subscribe(),
                reloader,
                source,
                directory,
            }
        }

        /// Reads the override.
        async fn read(&mut self) {
            let read = self.source.read().await;
            self.reloader.update(0, read);
        }

        /// Publishes `document` as the override and reads it.
        async fn publish(&mut self, document: &str) {
            std::fs::write(self.directory.path().join("override.toml"), document).unwrap();
            self.read().await;
        }

        fn limit(&self) -> u32 {
            self.config.borrow().limit
        }
    }

    #[tokio::test]
    async fn the_static_configuration_applies_without_an_override() {
        let mut setup = Setup::new().await;
        setup.read().await;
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

        setup.read().await;
        assert_eq!(setup.limit(), 1);
        assert!(setup.reloader.overrides[0].document.is_empty());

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
            name: "test".to_string(),
            source: Source::File("override.toml".into()),
            poll_interval: Duration::from_mins(1),
            allowed_paths: AllowList::default(),
        };
        let render = |table: Table| Ok(table.try_into::<Config>()?);
        assert!(Reloader::new(&[config], toml::from_str("limit = 1").unwrap(), render).is_err());
    }

    /// An override that may change every setting.
    fn config(name: &str) -> DynamicConfig {
        DynamicConfig {
            name: name.to_string(),
            source: Source::File("override.toml".into()),
            poll_interval: Duration::from_mins(1),
            allowed_paths: AllowList::from(["limit", "mode"]),
        }
    }

    #[test]
    fn applies_the_overrides_in_their_order() {
        let render = |table: Table| Ok(table.try_into::<Config>()?);
        let base = toml::from_str(BASE).unwrap();
        let mut reloader =
            Reloader::new(&[config("first"), config("second")], base, render).unwrap();
        let config = reloader.sender.subscribe();
        let publish = |reloader: &mut Reloader<Config>, index, document: &str| {
            reloader.update(index, Ok(Some(document.to_string())));
        };
        let expected = |limit, mode: &str| Config {
            limit,
            mode: mode.to_string(),
        };

        publish(&mut reloader, 0, "limit = 5\nmode = \"first\"");
        publish(&mut reloader, 1, "limit = 7");
        assert_eq!(**config.borrow(), expected(7, "first"));

        // rejected
        publish(&mut reloader, 1, "mode = 3");
        assert_eq!(**config.borrow(), expected(7, "first"));

        reloader.update(1, Ok(None));
        assert_eq!(**config.borrow(), expected(5, "first"));
    }

    #[test]
    fn applies_overrides_that_only_render_once_both_changed() {
        // As with two drivers that must not both be suspended.
        let render = |table: Table| {
            let config: Config = table.try_into()?;
            anyhow::ensure!(config.limit > 0 || config.mode != "off", "all is off");
            Ok(config)
        };
        let base = toml::from_str(BASE).unwrap();
        let mut reloader =
            Reloader::new(&[config("first"), config("second")], base, render).unwrap();
        let config = reloader.sender.subscribe();
        reloader.update(0, Ok(Some("limit = 0".to_string())));
        reloader.update(1, Ok(Some("limit = 0".to_string())));

        // with the second override's limit, it does not render
        reloader.update(0, Ok(Some("mode = \"off\"".to_string())));
        assert_eq!(config.borrow().limit, 0);

        reloader.update(1, Ok(Some("mode = \"off\"".to_string())));
        assert_eq!(
            (config.borrow().limit, config.borrow().mode.as_str()),
            (1, "off")
        );
    }

    #[test]
    fn an_override_cannot_hide_what_another_one_gets_wrong() {
        let render = |table: Table| Ok(table.try_into::<Config>()?);
        let base = toml::from_str(BASE).unwrap();
        let mut reloader =
            Reloader::new(&[config("first"), config("second")], base, render).unwrap();
        let config = reloader.sender.subscribe();
        reloader.update(1, Ok(Some("limit = 5".to_string())));
        // the second override would set the limit it gets wrong
        reloader.update(0, Ok(Some("limit = \"many\"".to_string())));

        reloader.update(1, Ok(None));
        assert_eq!(config.borrow().limit, 1);
    }

    #[test]
    fn an_override_that_is_not_toml_is_not_quoted() {
        let err = toml::from_str::<Table>(r#"url = "http://example.test/TOKEN"#).unwrap_err();
        let err = parse_error(err).to_string();
        assert!(!err.contains("TOKEN"), "{err}");
    }

    #[tokio::test]
    async fn the_overrides_have_different_names() {
        let config = DynamicConfig {
            name: "same".to_string(),
            source: Source::File("override.toml".into()),
            poll_interval: Duration::from_mins(1),
            allowed_paths: AllowList::default(),
        };
        let render = |table: Table| Ok(table.try_into::<Config>()?);
        let configs = [config.clone(), config];
        assert!(
            spawn(&configs, toml::from_str(BASE).unwrap(), render)
                .await
                .is_err()
        );
    }
}
