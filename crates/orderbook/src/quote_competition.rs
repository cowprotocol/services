//! The competitions that quotes come from. While the orderbook runs, they
//! follow the drivers that the configuration lists.

use {
    anyhow::{Result, ensure},
    configs::{
        native_price_estimators::ExternalSolver,
        order_quoting::OrderQuoting,
        orderbook::Configuration,
    },
    gas_price_estimation::GasPriceEstimating,
    price_estimation::{
        PriceEstimating,
        competition::CompetitionEstimator,
        factory::PriceEstimatorFactory,
        native::NativePriceEstimating,
        reloadable::Reloadable,
    },
    std::{num::NonZeroUsize, sync::Arc},
    tokio::sync::watch,
};

type Estimator = CompetitionEstimator<Arc<dyn PriceEstimating>>;

#[derive(Clone)]
pub struct QuoteCompetitions {
    /// Ranks the quotes that pass verification first.
    pub verified: Arc<Reloadable<Estimator>>,
    pub unverified: Arc<Reloadable<Estimator>>,
    /// Does not wait for every driver.
    pub fast: Arc<Reloadable<Estimator>>,
}

impl QuoteCompetitions {
    /// Builds the competitions for the drivers of `config`.
    ///
    /// With `reloaded`, the drivers are the ones of the configuration it
    /// holds, and the competitions are built again whenever that configuration
    /// lists other drivers.
    pub fn new(
        mut builder: Builder,
        config: &OrderQuoting,
        mut reloaded: Option<watch::Receiver<Arc<Configuration>>>,
    ) -> Result<Self> {
        let drivers = match &mut reloaded {
            Some(reloaded) => quote_drivers(&reloaded.borrow_and_update().order_quoting),
            None => quote_drivers(config),
        };
        let estimators = builder.build(&drivers)?;
        let competitions = Self {
            verified: Arc::new(Reloadable::new(estimators.verified)),
            unverified: Arc::new(Reloadable::new(estimators.unverified)),
            fast: Arc::new(Reloadable::new(estimators.fast)),
        };

        if let Some(mut reloaded) = reloaded {
            let competitions = competitions.clone();
            let mut drivers = Drivers {
                current: drivers,
                replace: Box::new(move |drivers| {
                    let estimators = builder.build(drivers)?;
                    competitions.verified.replace(estimators.verified);
                    competitions.unverified.replace(estimators.unverified);
                    competitions.fast.replace(estimators.fast);
                    Ok(())
                }),
            };
            tokio::spawn(async move {
                while reloaded.changed().await.is_ok() {
                    let config = reloaded.borrow_and_update().clone();
                    drivers.apply(&config.order_quoting);
                }
            });
        }
        Ok(competitions)
    }
}

/// What the competitions are built from, next to the drivers.
pub struct Builder {
    pub factory: PriceEstimatorFactory,
    pub native: Arc<dyn NativePriceEstimating>,
    pub gas: Arc<dyn GasPriceEstimating>,
    pub fast_results_required: NonZeroUsize,
}

struct Estimators {
    verified: Arc<Estimator>,
    unverified: Arc<Estimator>,
    fast: Arc<Estimator>,
}

impl Builder {
    fn build(&mut self, drivers: &[ExternalSolver]) -> Result<Estimators> {
        ensure!(!drivers.is_empty(), "no driver to quote with");
        Ok(Estimators {
            verified: self
                .factory
                .price_estimator(drivers, self.native.clone(), self.gas.clone()),
            unverified: self.factory.unverified_price_estimator(
                drivers,
                self.native.clone(),
                self.gas.clone(),
            ),
            fast: self.factory.fast_price_estimator(
                drivers,
                self.fast_results_required,
                self.native.clone(),
                self.gas.clone(),
            ),
        })
    }
}

/// The drivers that are quoted with, and how others are put in their place.
struct Drivers {
    current: Vec<ExternalSolver>,
    replace: Replace,
}

/// Puts the given drivers in place of the current ones.
type Replace = Box<dyn FnMut(&[ExternalSolver]) -> Result<()> + Send>;

impl Drivers {
    /// Replaces the drivers if `config` lists other ones. The current ones
    /// stay if the listed ones cannot be put in their place.
    fn apply(&mut self, config: &OrderQuoting) {
        let listed = quote_drivers(config);
        if listed == self.current {
            return;
        }
        if let Err(err) = (self.replace)(&listed) {
            tracing::error!(?err, "could not replace the drivers to quote with");
            return;
        }
        let drivers: Vec<_> = listed.iter().map(|driver| &driver.name).collect();
        tracing::info!(?drivers, "replaced the drivers to quote with");
        self.current = listed;
    }
}

fn quote_drivers(config: &OrderQuoting) -> Vec<ExternalSolver> {
    config
        .price_estimation_drivers
        .iter()
        .map(|driver| ExternalSolver {
            name: driver.name.clone(),
            url: driver.url.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        configs::order_quoting,
        std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    fn config(drivers: &[&str]) -> OrderQuoting {
        OrderQuoting::test_with_drivers(
            drivers
                .iter()
                .map(|name| order_quoting::ExternalSolver::new(name, &format!("http://{name}")))
                .collect(),
        )
    }

    fn names(drivers: &[ExternalSolver]) -> Vec<String> {
        drivers.iter().map(|driver| driver.name.clone()).collect()
    }

    #[test]
    fn replaces_the_drivers_when_other_ones_are_listed() {
        let replacements = Arc::new(Mutex::new(vec![]));
        let mut drivers = Drivers {
            current: quote_drivers(&config(&["follow-a", "follow-b", "follow-c"])),
            replace: Box::new({
                let replacements = replacements.clone();
                move |drivers| {
                    replacements.lock().unwrap().push(names(drivers));
                    Ok(())
                }
            }),
        };

        drivers.apply(&config(&["follow-a", "follow-b", "follow-c"]));
        assert_eq!(
            names(&drivers.current),
            ["follow-a", "follow-b", "follow-c"]
        );
        assert!(replacements.lock().unwrap().is_empty());

        drivers.apply(&config(&["follow-a", "follow-c"]));
        assert_eq!(names(&drivers.current), ["follow-a", "follow-c"]);
        assert_eq!(
            *replacements.lock().unwrap(),
            [vec!["follow-a", "follow-c"]]
        );

        drivers.apply(&config(&["follow-a", "follow-c"]));
        assert_eq!(names(&drivers.current), ["follow-a", "follow-c"]);
        assert_eq!(replacements.lock().unwrap().len(), 1);

        drivers.apply(&config(&["follow-a", "follow-b", "follow-c"]));
        assert_eq!(
            names(&drivers.current),
            ["follow-a", "follow-b", "follow-c"]
        );
        assert_eq!(
            *replacements.lock().unwrap(),
            [
                vec!["follow-a", "follow-c"],
                vec!["follow-a", "follow-b", "follow-c"]
            ]
        );
    }

    #[test]
    fn keeps_the_drivers_if_the_listed_ones_cannot_be_put_in_place() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut drivers = Drivers {
            current: quote_drivers(&config(&["keep-a", "keep-b"])),
            replace: Box::new({
                let attempts = attempts.clone();
                move |_| {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    anyhow::bail!("cannot be built")
                }
            }),
        };

        drivers.apply(&config(&["keep-a"]));
        assert_eq!(names(&drivers.current), ["keep-a", "keep-b"]);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);

        // tried again, because the listed drivers are still not the current
        // ones
        drivers.apply(&config(&["keep-a"]));
        assert_eq!(names(&drivers.current), ["keep-a", "keep-b"]);
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }
}
