//! Winner selection over the chain-generic arbitrator.

use {
    crate::{
        domain::{
            auction::Auction,
            cycle::{Ranking, SolanaCycle, Solution},
        },
        run_loop::WinnerSelection,
    },
    chain_types::solana::{Pubkey, Solana},
    winner_selection::{Arbitrator, AuctionContext},
};

/// Runs the generic fair-combinatorial arbitrator over the drivers'
/// solutions.
pub struct SolanaArbitrator {
    inner: Arbitrator<Solana>,
}

impl SolanaArbitrator {
    pub fn new(max_winners: usize, wrapped_native: Pubkey) -> Self {
        Self {
            inner: Arbitrator {
                max_winners,
                wrapped_native,
            },
        }
    }
}

impl WinnerSelection<SolanaCycle> for SolanaArbitrator {
    fn arbitrate(&self, solutions: Vec<Solution>, auction: &Auction) -> Ranking {
        let drivers = solutions
            .iter()
            .map(|solution| {
                (
                    (solution.inner.solver(), solution.inner.id()),
                    solution.driver_index,
                )
            })
            .collect();
        let fees = solutions
            .iter()
            .map(|solution| {
                (
                    (solution.inner.solver(), solution.inner.id()),
                    solution.fees.clone(),
                )
            })
            .collect();

        // Every auction order gets an entry, an empty one when no policy
        // applies: the arbitrator scores only orders it finds here.
        let fee_policies = auction
            .orders
            .iter()
            .map(|order| {
                let policies = order.protocol_fees.iter().map(|fee| fee.policy);
                (order.uid, policies.collect())
            })
            .collect();
        // A solution trading a token the auction carries no price for gets
        // no score and loses to scored ones.
        let native_prices = auction.native_prices.clone();
        let context = AuctionContext::<Solana> {
            fee_policies,
            surplus_capturing_jit_order_owners: Default::default(),
            native_prices,
        };

        let inner = self.inner.arbitrate(
            solutions
                .into_iter()
                .map(|solution| solution.inner)
                .collect(),
            &context,
        );
        for winner in inner.winners() {
            tracing::info!(solver = %winner.solver(), solution = winner.id(), "winner");
        }
        let reference_scores = self.inner.compute_reference_scores(&inner, &context);
        Ranking {
            inner,
            drivers,
            fees,
            reference_scores,
        }
    }
}
