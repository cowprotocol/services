use {
    alloy_primitives::{Address, Bytes, FixedBytes, U256, hex},
    alloy_rpc_types::trace::geth::CallFrame,
    alloy_sol_types::SolCall,
    anyhow::Context as _,
    contracts::{
        ERC20::ERC20,
        ERC1271SignatureValidator::ERC1271SignatureValidator,
        FlashLoanRouter::FlashLoanRouter,
        GPv2AllowListAuthentication::GPv2AllowListAuthentication,
        GPv2Settlement::GPv2Settlement,
        ICowWrapper::ICowWrapper,
    },
};

#[derive(Debug, PartialEq, Eq)]
pub struct SimulationReport {
    pub events: Vec<Event>,
    pub returned_bytes: Option<Bytes>,
    pub revert: Option<String>,
}

impl SimulationReport {
    pub fn eip1271_gas_cost(&self, target: &Address) -> Result<u64, anyhow::Error> {
        for event in &self.events {
            let Event::Eip1271SignatureCheck { owner, gas, .. } = event else {
                continue;
            };
            if target != owner {
                continue;
            }
            // in reality this overflow can't actually happen
            return u64::try_from(gas).context("gas cost overflowed u64");
        }
        Err(anyhow::anyhow!(
            "could not find eip1271 signature check for target"
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Wrapper runs setup code before calling next wrapper or settlement
    /// contract. We also consider the flashloan router a wrapper.
    WrapperEntered {
        wrapper: Address,
    },
    /// The wrapper chain's setup code ran successfully and now we reached the
    /// `settle()` function.
    SettlementEntered,
    /// `settle()` checked whether its caller is an allowlisted solver.
    SolverCheck {
        solver: Address,
        allowed: bool,
    },
    /// The trampoline contract catches reverts of user hooks so any revert
    /// inside the hook gets surfaced as a `caught_error`.
    Hook {
        target: Address,
        caught_error: Option<String>,
    },
    /// The trampoline reverted before running all hooks, which it only does
    /// if a hook's gas limit exceeds the gas left.
    HooksAborted {
        revert: String,
    },
    /// Information about the `isValidSignature()` call required for EIP 1271
    /// signatures.
    Eip1271SignatureCheck {
        revert: Option<String>,
        gas: U256,
        owner: Address,
        /// Whether the call returned the EIP-1271 magic value, i.e. accepted
        /// the signature.
        valid: bool,
    },
    /// The settlement contract read an ERC20 balance.
    BalanceOf {
        balance: U256,
    },
    /// The settlement contract read an ERC20 allowance.
    Allowance {
        allowance: U256,
    },
    /// All orders had valid signatures.
    AllSignatureChecksSuccessful,
    /// ERC20 token transfer into or from the settlement contract.
    Transfer {
        token: Address,
        from: Address,
        to: Address,
        amount: U256,
        revert: Option<String>,
    },
    /// The settlement contract sent native ETH, e.g. to pay out an order.
    NativeTransfer {
        to: Address,
        amount: U256,
        revert: Option<String>,
    },
    /// `settle()` call terminated.
    SettlementExited {
        revert: Option<String>,
    },
    /// We reached the wrapper's post `settle()` clean up logic.
    WrapperExited {
        wrapper: Address,
        revert: Option<String>,
    },
    EndOfSimulation {
        reason: Option<String>,
    },
}

pub struct Context<'a> {
    pub settlement: &'a Address,
    pub vault_relayer: &'a Address,
    pub trampoline: &'a Address,
    pub authenticator: &'a Address,
}

pub fn generate_settlement_report(context: Context, trace: CallFrame) -> SimulationReport {
    let mut events = Vec::new();
    process_frame(&trace, &context, &mut events);
    events.push(Event::EndOfSimulation {
        reason: revert_message(&trace),
    });
    SimulationReport {
        events,
        revert: revert_message(&trace),
        returned_bytes: trace.output,
    }
}

/// Traverses the call stack and pushes relevant calls to `events`.
/// Introspection of the `settle()` call gets forwarded to
/// [`process_settle_frame`].
fn process_frame(root: &CallFrame, ctx: &Context, events: &mut Vec<Event>) {
    // Each stack entry is (frame, emit_exit): when emit_exit is true the frame
    // has already been entered and we only need to push the WrapperExited
    // event.
    let mut stack: Vec<(&CallFrame, bool)> = vec![(root, false)];

    while let Some((frame, emit_wrapper_exit)) = stack.pop() {
        let to = frame.to.unwrap_or_default();

        if emit_wrapper_exit {
            events.push(Event::WrapperExited {
                wrapper: to,
                revert: revert_message(frame),
            });
            continue;
        }

        if ICowWrapper::wrappedSettleCall::abi_decode(&frame.input).is_ok()
            // since flashloans are just a specific variant of a wrapper we just consider
            // them the same thing
            || FlashLoanRouter::flashLoanAndSettleCall::abi_decode(&frame.input).is_ok()
        {
            events.push(Event::WrapperEntered { wrapper: to });
            stack.push((frame, true)); // deferred WrapperExited, fires after children
            for child_call in frame.calls.iter().rev() {
                stack.push((child_call, false));
            }
        } else if to == *ctx.settlement
            && GPv2Settlement::settleCall::abi_decode(&frame.input).is_ok()
        {
            // process_settle_frame is non-recursive so handle children inline.
            events.push(Event::SettlementEntered);
            for child_call in &frame.calls {
                process_settle_frame(child_call, ctx, events);
            }
            events.push(Event::SettlementExited {
                revert: revert_message(frame),
            });
        } else {
            for child_call in frame.calls.iter().rev() {
                stack.push((child_call, false));
            }
        }
    }
}

/// This function expects to get the [`CallFrame`] of the `settle()` call to be
/// passed in. Since we are only interested in a relatively high level report of
/// the `settle()` call this function does not traverse the call stack to the
/// end from here.
fn process_settle_frame(frame: &CallFrame, ctx: &Context, events: &mut Vec<Event>) {
    let to = frame.to.unwrap_or_default();

    if to == *ctx.trampoline {
        for child_call in &frame.calls {
            events.push(Event::Hook {
                target: child_call.to.unwrap_or_default(),
                caught_error: revert_message(child_call),
            });
        }
        if let Some(revert) = revert_message(frame) {
            events.push(Event::HooksAborted { revert });
        }
    } else if to == *ctx.authenticator
        && let Ok(call) = GPv2AllowListAuthentication::isSolverCall::abi_decode(&frame.input)
    {
        events.push(Event::SolverCheck {
            solver: call.prospectiveSolver,
            allowed: decoded_output::<GPv2AllowListAuthentication::isSolverCall>(frame)
                == Some(true),
        });
    } else if to == *ctx.vault_relayer {
        // Inside `settle()` we only call the vault relayer to transfer funds
        // into the settlement contract. Since this happens AFTER the
        // signature check and signature checks don't always require
        // `CALL`s we use this checkpoint to also signal that the
        // `SignatureCheck` was successful.
        events.push(Event::AllSignatureChecksSuccessful);

        for child_call in &frame.calls {
            if let Ok(call) = ERC20::transferFromCall::abi_decode(&child_call.input) {
                events.push(Event::Transfer {
                    token: child_call.to.unwrap_or_default(),
                    from: call.sender,
                    to: call.recipient,
                    amount: call.amount,
                    revert: transfer_failure::<ERC20::transferFromCall>(child_call),
                });
            }
        }
    } else if let Ok(call) = ERC20::transferCall::abi_decode(&frame.input) {
        events.push(Event::Transfer {
            token: to,
            from: frame.from,
            to: call.recipient,
            amount: call.amount,
            revert: transfer_failure::<ERC20::transferCall>(frame),
        });
    } else if frame.input.is_empty()
        && let Some(amount) = frame.value.filter(|value| !value.is_zero())
    {
        events.push(Event::NativeTransfer {
            to,
            amount,
            revert: revert_message(frame),
        });
    } else if ERC1271SignatureValidator::isValidSignatureCall::abi_decode(&frame.input).is_ok() {
        events.push(Event::Eip1271SignatureCheck {
            gas: frame.gas_used,
            revert: frame.revert_reason.clone(),
            owner: to,
            valid: decoded_output::<ERC1271SignatureValidator::isValidSignatureCall>(frame)
                == Some(EIP1271_MAGIC_VALUE),
        });
    } else if ERC20::balanceOfCall::abi_decode(&frame.input).is_ok()
        && let Some(balance) = decoded_output::<ERC20::balanceOfCall>(frame)
    {
        events.push(Event::BalanceOf { balance });
    } else if ERC20::allowanceCall::abi_decode(&frame.input).is_ok()
        && let Some(allowance) = decoded_output::<ERC20::allowanceCall>(frame)
    {
        events.push(Event::Allowance { allowance });
    }
}

/// What `isValidSignature()` returns for a valid signature.
const EIP1271_MAGIC_VALUE: FixedBytes<4> = FixedBytes(hex!("1626ba7e"));

/// Decodes the return value of a call that didn't revert.
fn decoded_output<C: SolCall>(call: &CallFrame) -> Option<C::Return> {
    if call.error.is_some() {
        return None;
    }
    C::abi_decode_returns(call.output.as_deref()?).ok()
}

/// Why a token transfer failed. Some tokens return `false` instead of
/// reverting, which the settlement contract treats as a failure too. Tokens
/// returning nothing succeeded.
fn transfer_failure<C: SolCall<Return = bool>>(call: &CallFrame) -> Option<String> {
    revert_message(call).or_else(|| {
        (decoded_output::<C>(call) == Some(false)).then(|| "transfer returned false".to_owned())
    })
}

/// Extracts the most relevant revert message from the call by preferring
/// `revert_reason` (failed SC assertion) over `error` (EVM error).
fn revert_message(call: &CallFrame) -> Option<String> {
    if call.revert_reason.as_ref().is_none_or(String::is_empty) {
        call.error.clone()
    } else {
        call.revert_reason.clone()
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy_primitives::{address, b256, uint},
        alloy_provider::ext::DebugApi,
        alloy_rpc_types::trace::geth::{CallConfig, GethDebugTracingOptions},
        ethrpc::Web3,
    };

    #[test]
    fn records_events_inside_settle() {
        let settlement = Address::repeat_byte(0x01);
        let vault_relayer = Address::repeat_byte(0x02);
        let token = Address::repeat_byte(0x03);
        let owner = Address::repeat_byte(0x04);
        let rejecting_signature_check = CallFrame {
            from: settlement,
            to: Some(owner),
            input: ERC1271SignatureValidator::isValidSignatureCall {
                hash: Default::default(),
                signature: Default::default(),
            }
            .abi_encode()
            .into(),
            output: Some(
                ERC1271SignatureValidator::isValidSignatureCall::abi_encode_returns(&FixedBytes(
                    [0; 4],
                ))
                .into(),
            ),
            ..Default::default()
        };
        let reverted_read = CallFrame {
            from: settlement,
            to: Some(token),
            input: ERC20::balanceOfCall { account: owner }.abi_encode().into(),
            error: Some("execution reverted".to_owned()),
            ..Default::default()
        };
        let transfer_returning_false = CallFrame {
            from: vault_relayer,
            to: Some(token),
            input: ERC20::transferFromCall {
                sender: owner,
                recipient: settlement,
                amount: U256::from(1),
            }
            .abi_encode()
            .into(),
            output: Some(ERC20::transferFromCall::abi_encode_returns(&false).into()),
            ..Default::default()
        };
        let trampoline = Address::repeat_byte(0x06);
        let hook = Address::repeat_byte(0x09);
        let aborted_hooks = CallFrame {
            from: settlement,
            to: Some(trampoline),
            error: Some("out of gas".to_owned()),
            calls: vec![CallFrame {
                from: trampoline,
                to: Some(hook),
                ..Default::default()
            }],
            ..Default::default()
        };
        let settle = CallFrame {
            to: Some(settlement),
            input: GPv2Settlement::settleCall {
                tokens: vec![],
                clearingPrices: vec![],
                trades: vec![],
                interactions: Default::default(),
            }
            .abi_encode()
            .into(),
            calls: vec![
                aborted_hooks,
                rejecting_signature_check,
                reverted_read,
                CallFrame {
                    from: settlement,
                    to: Some(vault_relayer),
                    calls: vec![transfer_returning_false],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let context = Context {
            settlement: &settlement,
            vault_relayer: &vault_relayer,
            trampoline: &trampoline,
            authenticator: &Address::repeat_byte(0x07),
        };

        let report = generate_settlement_report(context, settle);

        assert_eq!(
            report.events,
            vec![
                Event::SettlementEntered,
                Event::Hook {
                    target: hook,
                    caught_error: None,
                },
                Event::HooksAborted {
                    revert: "out of gas".to_owned(),
                },
                Event::Eip1271SignatureCheck {
                    revert: None,
                    gas: U256::ZERO,
                    owner,
                    valid: false,
                },
                Event::AllSignatureChecksSuccessful,
                Event::Transfer {
                    token,
                    from: owner,
                    to: settlement,
                    amount: U256::from(1),
                    revert: Some("transfer returned false".to_owned()),
                },
                Event::SettlementExited { revert: None },
                Event::EndOfSimulation { reason: None },
            ]
        );
    }

    #[ignore]
    #[tokio::test]
    async fn xdai_multiple_wrappers() {
        let provider = Web3::new_from_env().provider;
        let trace = provider
            .debug_trace_transaction_call(
                b256!("0xb355c209672c9289316d1ae41ce1722a16b60e9aaf57576ec6c5a570a4afefc0"),
                GethDebugTracingOptions::call_tracer(CallConfig::default()),
            )
            .await
            .unwrap();
        let context = Context {
            settlement: &address!("0xf553d092b50bdcbdded1a99af2ca29fbe5e2cb13"),
            vault_relayer: &address!("0xc7242d167563352e2bca4d71c043fbe542db8fb2"),
            trampoline: &address!("0xd496f9fcfba14d7bd1e45e4840d38ad85ded14dd"),
            // Solver checks are covered by
            // `mainnet_detects_caught_hook_reverts`.
            authenticator: &Address::ZERO,
        };
        let report = generate_settlement_report(context, trace);

        assert_eq!(
            report
                .eip1271_gas_cost(&address!("0xcbf50aa2d442548aed93915da99d827e71473dd1"))
                .unwrap(),
            7703
        );
        assert!(report.eip1271_gas_cost(&Address::ZERO).is_err());
        assert_eq!(
            report,
            SimulationReport {
                events: vec![
                    Event::WrapperEntered {
                        wrapper: address!("0x2e3fdee28d7224ed140b4ea08c57f47546679363"),
                    },
                    Event::WrapperEntered {
                        wrapper: address!("0x531636e6e18f3a52c283accda39d7185e4597a37"),
                    },
                    Event::SettlementEntered,
                    Event::Eip1271SignatureCheck {
                        revert: None,
                        gas: uint!(7703_U256),
                        owner: address!("0xcbf50aa2d442548aed93915da99d827e71473dd1"),
                        valid: true,
                    },
                    Event::AllSignatureChecksSuccessful,
                    Event::Transfer {
                        token: address!("0xe91d153e0b41518a2ce8dd3d7944fa863463a97d"),
                        from: address!("0xcbf50aa2d442548aed93915da99d827e71473dd1"),
                        to: address!("0xf553d092b50bdcbdded1a99af2ca29fbe5e2cb13"),
                        amount: uint!(400000000000000000_U256),
                        revert: None,
                    },
                    Event::Transfer {
                        token: address!("0x6a023ccd1ff6f2045c3309768ead9e68f978f6e1"),
                        from: address!("0xf553d092b50bdcbdded1a99af2ca29fbe5e2cb13"),
                        to: address!("0xcbf50aa2d442548aed93915da99d827e71473dd1"),
                        amount: uint!(237830129172216_U256),
                        revert: None,
                    },
                    Event::SettlementExited { revert: None },
                    Event::WrapperExited {
                        wrapper: address!("0x531636e6e18f3a52c283accda39d7185e4597a37"),
                        revert: None,
                    },
                    Event::WrapperExited {
                        wrapper: address!("0x2e3fdee28d7224ed140b4ea08c57f47546679363"),
                        revert: None,
                    },
                    Event::EndOfSimulation { reason: None },
                ],
                returned_bytes: Some(
                    alloy_primitives::hex!(
                        "0xd20e71e700000000000000000000000000000000000000000000000000000000"
                    )
                    .into(),
                ),
                revert: None,
            }
        );
    }

    #[ignore]
    #[tokio::test]
    async fn mainnet_detects_caught_hook_reverts() {
        let provider = Web3::new_from_env().provider;
        let trace = provider
            .debug_trace_transaction_call(
                b256!("0x642ba5e7461210e1190e4a63c85e7aafdb7fa15b2910cc7eaba4b66016481072"),
                GethDebugTracingOptions::call_tracer(CallConfig::default()),
            )
            .await
            .unwrap();
        let context = Context {
            settlement: &address!("0x9008d19f58aabd9ed0d60971565aa8510560ab41"),
            vault_relayer: &address!("0xc92e8bdf79f0507f65a392b0ab4667716bfe0110"),
            trampoline: &address!("0x60bf78233f48ec42ee3f101b9a05ec7878728006"),
            authenticator: &address!("0x2c4c28ddbdac9c5e7055b4c863b72ea0149d8afe"),
        };
        let report = generate_settlement_report(context, trace);
        assert_eq!(
            report,
            SimulationReport {
                events: vec![
                    Event::SettlementEntered,
                    Event::SolverCheck {
                        solver: address!("0x6bf97afe2d2c790999cded2a8523009eb8a0823f"),
                        allowed: true,
                    },
                    // tx succeeded despite the hook throwing an error. Also
                    // despite the trampoline contract catching the error we can
                    // still see the revert message.
                    Event::Hook {
                        target: address!("0xc139190f447e929f090edeb554d95abb8b18ac1c"),
                        caught_error: Some("ERC20Permit: invalid signature".to_string()),
                    },
                    // no additional information about the signature check is
                    // available as we can only recover that for eip 1271
                    // signatures and the order used a different signing scheme
                    Event::AllSignatureChecksSuccessful,
                    Event::Transfer {
                        token: address!("0xc139190f447e929f090edeb554d95abb8b18ac1c"),
                        from: address!("0x255a1804125356422354f0252b182b8efad1b329"),
                        to: address!("0x9008d19f58aabd9ed0d60971565aa8510560ab41"),
                        amount: uint!(800000000000000000000_U256),
                        revert: None,
                    },
                    Event::Transfer {
                        token: address!("0x6f40d4a6237c257fff2db00fa0510deeecd303eb"),
                        from: address!("0x9008d19f58aabd9ed0d60971565aa8510560ab41"),
                        to: address!("0x255a1804125356422354f0252b182b8efad1b329"),
                        amount: uint!(792079207920792079208_U256),
                        revert: None,
                    },
                    Event::SettlementExited { revert: None },
                    Event::EndOfSimulation { reason: None },
                ],
                revert: None,
                returned_bytes: None,
            }
        );
    }
}
