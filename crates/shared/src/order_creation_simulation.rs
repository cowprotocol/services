use {
    alloy::{
        primitives::{Address, U256},
        sol_types::SolCall,
    },
    anyhow::anyhow,
    async_trait::async_trait,
    contracts::ERC20::ERC20,
    model::{
        interaction::InteractionData,
        order::{Order, OrderKind},
        signature::{Signature, SigningScheme},
    },
    simulator::{
        report::{Event, SimulationReport},
        simulation_builder::{
            self,
            AccessLists,
            AccountOverrideRequest,
            Block,
            EthCallInputs,
            ExecutionAmount,
            PriceEncoding,
            SettlementSimulator,
            Solver,
        },
        tenderly,
    },
};

/// Outcome of the order creation simulation.
#[derive(Debug)]
pub enum OrderSimulationError {
    /// The simulation ran and the transaction reverted. `reason` is the
    /// revert string returned by the EVM (or a Tenderly reason string).
    /// `tenderly_request` carries the full payload (calldata, state
    /// overrides, block) needed to replay the simulation manually or against
    /// Tenderly's API, independent of whether `tenderly_url` was produced.
    /// `cause` and `tenderly_request` are boxed because inline copies would
    /// blow up `Result<(), OrderSimulationError>`'s stack footprint.
    Reverted {
        reason: String,
        cause: Box<RevertCause>,
        summary: Vec<Event>,
        tenderly_url: Option<String>,
        tenderly_request: Option<Box<tenderly::dto::Request>>,
    },
    /// The simulation could not run (RPC failure, Tenderly error, malformed
    /// input, timeout). Treated as fail-open.
    Infra(anyhow::Error),
}

/// Why the order's settlement reverted in the simulation. It's the first thing
/// that went wrong, since later failures tend to be its consequences, e.g. a
/// failed permit pre-hook makes the sell token transfer fail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevertCause {
    /// A wrapper (or the flashloan router) reverted before calling `settle()`.
    WrapperSetupFailed { wrapper: Address, error: String },
    /// The account calling `settle()` (e.g. a wrapper or the flashloan
    /// router) isn't an allowlisted solver. That's a problem of our
    /// deployment, not of the order.
    CallerNotSolver { caller: Address },
    /// A pre-hook reverted before something else did. The trampoline catches
    /// hook reverts, so a failing hook alone doesn't revert the settlement.
    PreHookFailed { target: Address, error: String },
    /// A hook's gas limit exceeds the gas left, so the trampoline reverted
    /// instead of running it.
    HookGasLimitTooHigh,
    /// The owner rejected the order's EIP-1271 signature, or has no code to
    /// verify it.
    InvalidEip1271Signature,
    /// The owner had fewer sell tokens than the settlement tried to transfer.
    InsufficientBalance,
    /// The owner approved fewer sell tokens to the vault relayer than the
    /// settlement tried to transfer.
    InsufficientAllowance,
    /// Transferring the sell tokens reverted although balance and allowance
    /// suffice (e.g. the token blocks the owner), or they couldn't be read.
    SellTokenTransferFailed { error: String },
    /// Paying out the bought tokens to the receiver reverted, e.g. because it
    /// can't receive native ETH.
    PayoutFailed { error: String },
    /// A post-hook reverted before something else did, i.e. a wrapper's exit.
    PostHookFailed { target: Address, error: String },
    /// A wrapper (or the flashloan router) reverted after `settle()` returned.
    WrapperExitFailed { wrapper: Address, error: String },
    /// Anything else.
    Other,
}

pub struct SimulationSuccess {
    /// Returns how much gas was needed to verify the order's EIP 1271
    /// signature (if it had any).
    pub eip1271_signature_verification_gas: u64,
}

impl SimulationSuccess {
    /// Takes the EIP-1271 signature verification gas from the report. That
    /// also works if the simulation reverted, since `settle()` verifies
    /// signatures before transferring any tokens.
    fn try_from_report(
        order: &Order,
        report: &SimulationReport,
    ) -> Result<Self, OrderSimulationError> {
        let gas = if matches!(order.signature, Signature::Eip1271(_)) {
            report
                .eip1271_gas_cost(&order.metadata.owner)
                .map_err(OrderSimulationError::Infra)?
        } else {
            0
        };
        Ok(Self {
            eip1271_signature_verification_gas: gas,
        })
    }
}

/// Simulates an order's pre-hooks, swap, and post-hooks against the chain.
#[cfg_attr(any(test, feature = "test-util"), mockall::automock)]
#[async_trait]
pub trait OrderSimulating: Send + Sync {
    async fn simulate(
        &self,
        order: &Order,
        full_app_data: &str,
        full_balance_check: bool,
    ) -> Result<SimulationSuccess, OrderSimulationError>;
}

/// Drives [`SettlementSimulator`] to run a full-order simulation at order
/// creation time, including pre/post hooks, swap, and any wrapper chain.
pub struct OrderCreationSimulator {
    inner: SettlementSimulator,
}

impl OrderCreationSimulator {
    pub fn new(inner: SettlementSimulator) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl OrderSimulating for OrderCreationSimulator {
    #[tracing::instrument(skip_all, fields(order_uid = %order.metadata.uid))]
    async fn simulate(
        &self,
        order: &Order,
        full_app_data: &str,
        full_balance_check: bool,
    ) -> Result<SimulationSuccess, OrderSimulationError> {
        let inputs = self
            .prepare_simulation(order, full_app_data, full_balance_check)
            .await?;

        // Generating a failure report is more costly than a standard
        // simulation. To avoid unnecessary overhead in the happy path
        // we assume orders are well behaved and do a regular simulation
        // by default. Except when it's an EIP 1271 order in which case
        // we always have to run the more complex code to figure out how
        // much gas the signature check needs.
        if !matches!(order.signature, Signature::Eip1271(_)) && inputs.simulate().await.is_ok() {
            return Ok(SimulationSuccess {
                eip1271_signature_verification_gas: 0,
            });
        }

        analyze_simulation(order, inputs, full_balance_check).await
    }
}

impl OrderCreationSimulator {
    async fn prepare_simulation(
        &self,
        order: &Order,
        full_app_data: &str,
        full_balance_check: bool,
    ) -> Result<EthCallInputs, OrderSimulationError> {
        let amount_to_fill = match !order.data.partially_fillable || full_balance_check {
            true => ExecutionAmount::Full,
            false => {
                let sell_token = ERC20::new(order.data.sell_token, self.inner.provider());
                let sell_token_balance = sell_token
                    .balanceOf(order.metadata.owner)
                    .call()
                    .await
                    .unwrap_or_default();
                let clamped_sell_amount =
                    sell_token_balance.clamp(U256::ONE, order.data.sell_amount);
                let final_amount = match order.data.kind {
                    OrderKind::Sell => clamped_sell_amount,
                    // convert maxium sell amount to buy tokens
                    OrderKind::Buy => clamped_sell_amount
                        .checked_mul(order.data.buy_amount)
                        .and_then(|val| val.checked_div(order.data.sell_amount))
                        .unwrap_or(U256::ONE)
                        .max(U256::ONE),
                };
                ExecutionAmount::Explicit(final_amount)
            }
        };
        let sim_order = simulation_builder::Order::new(order.data)
            .with_signature(order.metadata.owner, order.signature.clone())
            .fill_at(amount_to_fill, PriceEncoding::LimitPrice);

        // Between the pre-interactions and the sell token transfer `settle()`
        // only checks signatures, which can't change state. So reading the
        // owner's balance and allowance after the pre-hooks shows what the
        // transfer sees, including the effects of wrappers and hooks.
        let owner = order.metadata.owner;
        let read_sell_token = |call_data| InteractionData {
            target: order.data.sell_token,
            value: U256::ZERO,
            call_data,
        };
        let sell_token_reads = [
            read_sell_token(ERC20::balanceOfCall { account: owner }.abi_encode()),
            read_sell_token(
                ERC20::allowanceCall {
                    owner,
                    spender: self.inner.vault_relayer_address(),
                }
                .abi_encode(),
            ),
        ];

        self.inner
            .new_simulation_builder()
            .with_orders([sim_order])
            .parameters_from_app_data(full_app_data)
            .map_err(|err| OrderSimulationError::Infra(anyhow!(err).context("parse app data")))?
            .append_pre_interactions(sell_token_reads)
            .from_solver(Solver::Fake(None))
            .provide_sufficient_buy_tokens()
            .presign_orders()
            .with_access_lists(AccessLists::Full)
            .at_block(Block::Latest)
            .build()
            .await
            .map_err(|err| OrderSimulationError::Infra(anyhow!(err).context("build")))
    }
}

/// Runs the simulation, handles errors caused by fundamental limitations of
/// the simulation approach or by orders that aren't funded yet and returns a
/// comprehensive report in case of an error.
async fn analyze_simulation(
    order: &Order,
    inputs: EthCallInputs,
    full_balance_check: bool,
) -> Result<SimulationSuccess, OrderSimulationError> {
    let report = inputs
        .simulation_report()
        .await
        .map_err(|err| OrderSimulationError::Infra(anyhow!(err).context("simulate")))?;

    let Some(revert_reason) = extract_critical_revert(
        order,
        inputs.simulator.settlement_address(),
        &inputs.failed_state_overrides,
        &report,
    ) else {
        return SimulationSuccess::try_from_report(order, &report);
    };

    let cause = revert_cause(order, inputs.simulator.settlement_address(), &report);
    if allow_underfunded_order(order, &inputs.simulator, &cause, full_balance_check).await? {
        tracing::debug!(
            ?cause,
            summary = ?report.events,
            "allow reverting order: owner prepared the sell token"
        );
        return SimulationSuccess::try_from_report(order, &report);
    }

    let tenderly = inputs.simulator.tenderly();
    let tenderly_request = inputs.to_tenderly_request().ok();
    let tenderly_url = match (tenderly, tenderly_request.as_ref()) {
        (Some(api), Some(req)) => api.simulate_and_share(req.clone()).await.ok(),
        _ => None,
    };
    Err(OrderSimulationError::Reverted {
        reason: revert_reason,
        cause: Box::new(cause),
        summary: report.events,
        tenderly_url,
        tenderly_request: tenderly_request.map(Box::new),
    })
}

/// Works out why the order's settlement reverted: the first thing that went
/// wrong.
fn revert_cause(order: &Order, settlement: Address, report: &SimulationReport) -> RevertCause {
    let owner = order.metadata.owner;
    let receiver = order.data.receiver.resolve(owner);
    let mut balance = None;
    let mut allowance = None;
    let mut settle_entered = false;
    let mut owner_signature_checked = false;
    let mut signatures_checked = false;

    for event in &report.events {
        match event {
            Event::SettlementEntered => settle_entered = true,
            Event::AllSignatureChecksSuccessful => signatures_checked = true,
            Event::BalanceOf { balance: read } => balance = Some(*read),
            Event::Allowance { allowance: read } => allowance = Some(*read),
            Event::WrapperExited {
                wrapper,
                revert: Some(error),
            } => {
                let (wrapper, error) = (*wrapper, error.clone());
                return match settle_entered {
                    true => RevertCause::WrapperExitFailed { wrapper, error },
                    false => RevertCause::WrapperSetupFailed { wrapper, error },
                };
            }
            Event::SolverCheck {
                solver,
                allowed: false,
            } => return RevertCause::CallerNotSolver { caller: *solver },
            Event::HooksAborted { .. } => return RevertCause::HookGasLimitTooHigh,
            Event::Hook {
                target,
                caught_error: Some(error),
            } => {
                let (target, error) = (*target, error.clone());
                return match signatures_checked {
                    true => RevertCause::PostHookFailed { target, error },
                    false => RevertCause::PreHookFailed { target, error },
                };
            }
            Event::Eip1271SignatureCheck {
                owner: signer,
                valid,
                ..
            } if signer == &owner => {
                if !valid {
                    return RevertCause::InvalidEip1271Signature;
                }
                owner_signature_checked = true;
            }
            Event::Transfer {
                token,
                from,
                to,
                amount,
                revert: Some(error),
            } => {
                let error = error.clone();
                if token == &order.data.sell_token && from == &owner && to == &settlement {
                    // Like the order validation's transfer check, a missing
                    // balance takes precedence over a missing allowance.
                    return if balance.is_some_and(|balance| balance < *amount) {
                        RevertCause::InsufficientBalance
                    } else if allowance.is_some_and(|allowance| allowance < *amount) {
                        RevertCause::InsufficientAllowance
                    } else {
                        RevertCause::SellTokenTransferFailed { error }
                    };
                }
                if from == &settlement && to == &receiver {
                    return RevertCause::PayoutFailed { error };
                }
                return RevertCause::Other;
            }
            Event::NativeTransfer {
                to,
                revert: Some(error),
                ..
            } if to == &receiver => {
                return RevertCause::PayoutFailed {
                    error: error.clone(),
                };
            }
            Event::SettlementExited { revert: Some(_) } => {
                // Before checking signatures `settle()` only checks its caller
                // and runs the pre-hooks, whose failures are handled above. So
                // if it reverted there without calling the owner's
                // `isValidSignature()`, the owner had no code, e.g. a smart
                // wallet that isn't deployed (yet).
                let unverifiable_signature = matches!(order.signature, Signature::Eip1271(_))
                    && !owner_signature_checked
                    && !signatures_checked;
                return match unverifiable_signature {
                    true => RevertCause::InvalidEip1271Signature,
                    false => RevertCause::Other,
                };
            }
            _ => {}
        }
    }
    RevertCause::Other
}

/// Analyzes the simulation and only surfaces a revert if it was critical
/// (as opposed to being caused by limitations of the simulation
/// approach).
fn extract_critical_revert(
    order: &Order,
    settlement: Address,
    failed_state_overrides: &[AccountOverrideRequest],
    report: &SimulationReport,
) -> Option<String> {
    let Some(revert) = &report.revert else {
        return None;
    };

    if disallow_broken_hook(report) {
        return Some(revert.clone());
    }

    if allow_failed_buy_token_transfer(order, settlement, failed_state_overrides, report) {
        tracing::debug!(
            summary = ?report.events,
            ?failed_state_overrides,
            "allow reverting order: buy token balance override failed"
        );
        return None;
    }

    if allow_unfunded_presign_order(order, settlement, report) {
        tracing::debug!(
            summary = ?report.events,
            "allow reverting order: unfunded presign order"
        );
        return None;
    }

    Some(revert.clone())
}

/// Because the trampoline contract catches reverts of hooks they will not
/// cause the settlement to revert outright. However, usually hooks are
/// required for an order to work so the revert that's ultimately caused by
/// the broken hook will only in a settlement revert later (e.g. when
/// flashloan can't be paid back correctly). Let's assume all hooks are
/// required and reject orders with broken ones.
fn disallow_broken_hook(report: &SimulationReport) -> bool {
    report
        .events
        .iter()
        .any(|e| matches!(e, Event::Hook { caught_error, .. } if caught_error.is_some()))
}

/// The simulation requires the settlement contract to have enough buy
/// tokens to pay out the order directly. But it's also possible that
/// we fail to compute the necessary state overrides for that.
/// To not prevent the creation of reasonable orders we allow placing
/// orders where ONLY the buy token transfer reverted AND we failed to
/// compute the required overrides.
fn allow_failed_buy_token_transfer(
    order: &Order,
    settlement: Address,
    failed_state_overrides: &[AccountOverrideRequest],
    report: &SimulationReport,
) -> bool {
    let receiver = order.data.receiver.resolve(order.metadata.owner);
    let buy_token_transfer_failed = report.events.iter().any(|e| {
        matches!(e,
            Event::Transfer { from, token, to, revert, .. }
                if revert.is_some()
                && from == &settlement
                && token == &order.data.buy_token
                && to == &receiver
        )
    });
    let buy_token_override_failed = failed_state_overrides.iter().any(|o| {
        matches!(o,
            AccountOverrideRequest::Balance { token, holder, .. }
                if token == &order.data.buy_token
                && holder == &settlement
        )
    });

    buy_token_transfer_failed && buy_token_override_failed
}

/// PreSign orders are currently the only ones that are allowed to be placed
/// without any balance at all. If we detect a revert of the sell token
/// transfer we allow it when it's a pre-sign order.
fn allow_unfunded_presign_order(
    order: &Order,
    settlement: Address,
    report: &SimulationReport,
) -> bool {
    let sell_token_transfer_failed = report.events.iter().any(|e| {
        matches!(e,
            Event::Transfer { from, token, to, revert, .. }
                if revert.is_some()
                && to == &settlement
                && token == &order.data.sell_token
                && from == &order.metadata.owner)
    });

    sell_token_transfer_failed && order.signature.scheme() == SigningScheme::PreSign
}

/// Orders may be placed before their owner holds or approved all the sell
/// tokens. As spam protection the owner must already have approved all of
/// them, or hold some and have approved some. That's judged by the owner's own
/// state, without hooks or wrappers, which could create balance and allowance
/// for free (e.g. with a flashloan and a permit). This only applies if the
/// missing funds were the first thing that went wrong, so e.g. a reverting
/// pre-hook still disqualifies the order as a pre-hook implies that the full
/// order setup should happen just in time.. Orders asking for a full balance
/// check don't get this exception either.
async fn allow_underfunded_order(
    order: &Order,
    simulator: &SettlementSimulator,
    cause: &RevertCause,
    full_balance_check: bool,
) -> Result<bool, OrderSimulationError> {
    let underfunded = matches!(
        cause,
        RevertCause::InsufficientBalance | RevertCause::InsufficientAllowance
    );
    if !underfunded || full_balance_check {
        return Ok(false);
    }

    let owner = order.metadata.owner;
    let sell_token = ERC20::new(order.data.sell_token, simulator.provider());
    let balance = sell_token.balanceOf(owner);
    let allowance = sell_token.allowance(owner, simulator.vault_relayer_address());
    let (balance, allowance) = match tokio::join!(balance.call(), allowance.call()) {
        (Ok(balance), Ok(allowance)) => (balance, allowance),
        (Err(err), _) | (_, Err(err)) => {
            return Err(OrderSimulationError::Infra(
                anyhow!(err).context("read the owner's sell token state"),
            ));
        }
    };
    Ok(allowance >= order.data.sell_amount || (!balance.is_zero() && !allowance.is_zero()))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        model::order::OrderBuilder,
        simulator::{
            report::{Event, SimulationReport},
            simulation_builder::AccountOverrideRequest,
        },
    };

    const SETTLEMENT: Address = Address::repeat_byte(0x11);
    const SELL_TOKEN: Address = Address::repeat_byte(0xaa);
    const BUY_TOKEN: Address = Address::repeat_byte(0xbb);
    const OWNER: Address = Address::repeat_byte(0xcc);

    fn report_with_revert(events: Vec<Event>) -> SimulationReport {
        SimulationReport {
            events,
            returned_bytes: None,
            revert: Some("revert".to_owned()),
        }
    }

    fn ok_report() -> SimulationReport {
        SimulationReport {
            events: vec![],
            returned_bytes: None,
            revert: None,
        }
    }

    fn buy_token_transfer_failed() -> Event {
        Event::Transfer {
            token: BUY_TOKEN,
            from: SETTLEMENT,
            to: OWNER,
            amount: U256::from(100),
            revert: Some("transfer failed".to_owned()),
        }
    }

    fn sell_token_transfer_failed() -> Event {
        Event::Transfer {
            token: SELL_TOKEN,
            from: OWNER,
            to: SETTLEMENT,
            amount: U256::from(100),
            revert: Some("transfer failed".to_owned()),
        }
    }

    fn buy_token_override_failed() -> AccountOverrideRequest {
        AccountOverrideRequest::Balance {
            token: BUY_TOKEN,
            holder: SETTLEMENT,
            amount: U256::from(100),
        }
    }

    fn check(
        order: &Order,
        failed_overrides: &[AccountOverrideRequest],
        report: &SimulationReport,
    ) -> Option<String> {
        extract_critical_revert(order, SETTLEMENT, failed_overrides, report)
    }

    #[test]
    fn no_revert_in_report_is_ok() {
        let order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .build();

        assert!(check(&order, &[], &ok_report()).is_none());
    }

    #[test]
    fn detects_unjust_buy_token_transfer_revert() {
        let mut order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .build();
        order.metadata.owner = OWNER;
        let report = report_with_revert(vec![buy_token_transfer_failed()]);

        assert!(check(&order, &[buy_token_override_failed()], &report).is_none());
    }

    #[test]
    fn surfaces_hook_revert_despite_buy_transfer_exception() {
        let mut order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .build();
        order.metadata.owner = OWNER;
        let broken_hook = Event::Hook {
            target: Address::repeat_byte(0x00),
            caught_error: Some("hook failed".to_owned()),
        };
        let report = report_with_revert(vec![broken_hook, buy_token_transfer_failed()]);

        assert!(check(&order, &[buy_token_override_failed()], &report).is_some());
    }

    #[test]
    fn allows_presign_sell_transfer_revert() {
        let order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .with_presign(OWNER)
            .build();
        let report = report_with_revert(vec![sell_token_transfer_failed()]);

        assert!(check(&order, &[], &report).is_none());
    }

    #[test]
    fn rejects_sell_transfer_revert_for_all_other_orders() {
        // EIP-712 order (default) — same failure must surface as a critical
        // revert.
        let order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .build();
        let report = report_with_revert(vec![sell_token_transfer_failed()]);

        assert!(check(&order, &[], &report).is_some());
    }

    #[test]
    fn buy_token_transfer_revert_is_critical_without_state_override_error() {
        // The transfer reverted but we *did* manage to set the balance
        // override, so this is a genuine problem and should not be
        // silenced.
        let mut order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .build();
        order.metadata.owner = OWNER;
        let report = report_with_revert(vec![buy_token_transfer_failed()]);

        assert!(check(&order, &[], &report).is_some());
    }

    #[test]
    fn pins_revert_on_first_failure() {
        let order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .with_eip1271(OWNER, vec![])
            .build();
        let mut ecdsa_order = OrderBuilder::default()
            .with_sell_token(SELL_TOKEN)
            .with_buy_token(BUY_TOKEN)
            .build();
        ecdsa_order.metadata.owner = OWNER;
        const WRAPPER: Address = Address::repeat_byte(0xee);
        const HOOK: Address = Address::repeat_byte(0xdd);
        let error = || "error".to_owned();
        let failure = |order: &Order, events: Vec<Event>| {
            revert_cause(order, SETTLEMENT, &report_with_revert(events))
        };
        let broken_hook = || Event::Hook {
            target: HOOK,
            caught_error: Some(error()),
        };
        let settle_reverted = || Event::SettlementExited {
            revert: Some(error()),
        };
        let wrapper_reverted = || Event::WrapperExited {
            wrapper: WRAPPER,
            revert: Some(error()),
        };

        assert_eq!(
            failure(
                &order,
                vec![
                    Event::WrapperEntered { wrapper: WRAPPER },
                    wrapper_reverted()
                ]
            ),
            RevertCause::WrapperSetupFailed {
                wrapper: WRAPPER,
                error: error()
            }
        );
        // Without an EIP-1271 signature, reverting before the signature checks
        // isn't a signature problem.
        assert_eq!(
            failure(
                &ecdsa_order,
                vec![Event::SettlementEntered, settle_reverted()]
            ),
            RevertCause::Other
        );
        // Balance and allowance suffice, so the token refused the transfer for
        // another reason. `sell_token_transfer_failed()` transfers 100 tokens.
        assert_eq!(
            failure(
                &ecdsa_order,
                vec![
                    Event::SettlementEntered,
                    Event::BalanceOf {
                        balance: U256::from(100)
                    },
                    Event::Allowance {
                        allowance: U256::from(100)
                    },
                    Event::AllSignatureChecksSuccessful,
                    sell_token_transfer_failed(),
                    settle_reverted(),
                ]
            ),
            RevertCause::SellTokenTransferFailed {
                error: "transfer failed".to_owned()
            }
        );
        // `buy_token_transfer_failed()` pays out to the owner.
        assert_eq!(
            failure(
                &ecdsa_order,
                vec![
                    Event::SettlementEntered,
                    Event::AllSignatureChecksSuccessful,
                    buy_token_transfer_failed(),
                    settle_reverted(),
                ]
            ),
            RevertCause::PayoutFailed {
                error: "transfer failed".to_owned()
            }
        );
        let unrelated_transfer_failed = Event::Transfer {
            token: BUY_TOKEN,
            from: SETTLEMENT,
            to: Address::repeat_byte(0xcd),
            amount: U256::from(1),
            revert: Some(error()),
        };
        assert_eq!(
            failure(
                &ecdsa_order,
                vec![
                    Event::SettlementEntered,
                    Event::AllSignatureChecksSuccessful,
                    unrelated_transfer_failed,
                    settle_reverted(),
                ]
            ),
            RevertCause::Other
        );
        // The wrapper probably failed because of the post-hook.
        assert_eq!(
            failure(
                &ecdsa_order,
                vec![
                    Event::WrapperEntered { wrapper: WRAPPER },
                    Event::SettlementEntered,
                    Event::AllSignatureChecksSuccessful,
                    broken_hook(),
                    Event::SettlementExited { revert: None },
                    wrapper_reverted(),
                ]
            ),
            RevertCause::PostHookFailed {
                target: HOOK,
                error: error()
            }
        );
        assert_eq!(
            failure(
                &ecdsa_order,
                vec![
                    Event::WrapperEntered { wrapper: WRAPPER },
                    Event::SettlementEntered,
                    Event::AllSignatureChecksSuccessful,
                    Event::SettlementExited { revert: None },
                    wrapper_reverted(),
                ]
            ),
            RevertCause::WrapperExitFailed {
                wrapper: WRAPPER,
                error: error()
            }
        );
    }
}
