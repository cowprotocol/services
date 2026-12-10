//! The decoder pulls `StreamUpdate`s from the ingester, decodes
//! settlement-program and SolFlow transactions, and persists typed events.

// TODO: `decode_solflow` is a stub (the on-chain SolFlow program does not
// exist).

use {
    crate::{
        config::Config,
        persistence::Postgres,
        types::{
            Signature,
            channel::StreamUpdate,
            errors::{DecodeError, PersistenceError},
            events::{
                CreatedOrder,
                DecodedEvent,
                FinalizedSettlement,
                OrderKind,
                SettlementEvent,
                TradeDelta,
            },
            order::OrderUid,
            slot::Slot,
            tx::{ResolvedInstruction, TxContext},
            wire::SubscribeUpdateTransactionInfo,
        },
    },
    bytes::Bytes,
    cow_settlement_interface::{
        Pubkey as InterfacePubkey,
        SettlementInstruction,
        data::intent::{
            EncodedOrderIntent,
            OrderIntent,
            OrderKind as InterfaceOrderKind,
            hash_bytes,
        },
        instruction::{
            InstructionInputParsing,
            cancel_order::CancelOrderInput,
            create_buffer::CreateBufferInput,
            create_order::CreateOrderInput,
            create_settlement_owned_order::CreateSettlementOwnedOrderInput,
            settle::{BeginSettleInput, FinalizeSettleInput},
        },
        recover_discriminator,
    },
    cow_solana_rpc::{CommitmentConfig, SolanaRPC},
    solana_sdk::pubkey::Pubkey,
    std::collections::BTreeMap,
    tokio::sync::mpsc::{self, Receiver},
};

/// The SPL Memo programs, v1, v3 and v4. All three carry the memo as UTF-8
/// instruction data.
const MEMO_PROGRAMS: [Pubkey; 3] = [
    Pubkey::from_str_const("Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo"),
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr"),
    Pubkey::from_str_const("Memo4c2pN8afCj432Lb7RMVKi9PbQnnW7ewFFaV3oAH"),
];

/// What a memo naming the quote of the order created next to it starts with.
/// The quote id follows in decimal, as in `cow:quote:42`.
const QUOTE_MEMO_PREFIX: &str = "cow:quote:";

/// Decoder component.
pub(crate) struct Decoder {
    /// Persistence layer.
    pub persistence: Postgres,

    /// RPC client the finalization audit checks signatures against.
    pub rpc: SolanaRPC,

    /// Incoming `StreamUpdate` from the ingester.
    pub rx: Receiver<StreamUpdate>,

    /// Settlement program id (filter target for the decoder).
    pub settlement_program: Pubkey,

    /// SolFlow program id (filter target for the decoder). Absent until the
    /// program exists.
    pub solflow_program: Option<Pubkey>,
}

impl Decoder {
    /// Construct a new decoder. The caller owns the channel capacity decision.
    pub fn new(
        persistence: Postgres,
        rpc: SolanaRPC,
        rx: Receiver<StreamUpdate>,
        settlement_program: Pubkey,
        solflow_program: Option<Pubkey>,
    ) -> Self {
        Self {
            persistence,
            rpc,
            rx,
            settlement_program,
            solflow_program,
        }
    }

    /// A decoder driven by RPC fetches instead of a stream: recovery pushes
    /// history through its decode and flush paths over a dedicated client.
    /// The channel sender is dropped, so `run` would return immediately.
    pub(crate) fn rpc_driven(config: &Config, persistence: Postgres) -> Self {
        let rpc = SolanaRPC::new_with_timeout_and_commitment(
            &config.rpc.endpoint,
            config.rpc.request_timeout,
            CommitmentConfig::confirmed(),
            "recovery",
        );
        let (_closed, rx) = mpsc::channel(1);
        Self::new(
            persistence,
            rpc,
            rx,
            config.chain.settlement_program_id,
            config.chain.solflow_program_id,
        )
    }

    /// Main loop. Drains the channel, decodes each transaction's tracked
    /// instructions, and persists the results. Returns when the ingester
    /// drops the sender.
    ///
    /// Events and dead letters are buffered per slot and flushed when the
    /// slot's confirmed status arrives: the stream delivers a slot's
    /// transactions before that status, so the status is the completeness
    /// signal. The watermark (`solana.indexer_state.slot`) advances to every
    /// confirmed slot, quiet ones included, and only after its buffers
    /// flushed. A persistence error aborts the decoder and the process: the
    /// watermark did not advance past anything unflushed, so the restart
    /// replays it.
    pub async fn run(&mut self) -> Result<(), PersistenceError> {
        let mut pending: BTreeMap<Slot, SlotBuffer> = BTreeMap::new();
        // In-memory mirror of the persisted watermark, spares redundant
        // writes and flags late transactions.
        let mut watermark: Option<Slot> = None;
        let mut finalized_through: Option<Slot> = None;
        while let Some(update) = self.rx.recv().await {
            let (slot, signature, inner) = match update {
                StreamUpdate::Tx {
                    slot,
                    signature,
                    inner,
                } => (slot, signature, inner),
                StreamUpdate::Confirmed { slot } => {
                    self.flush_confirmed(&mut pending, slot, &mut watermark)
                        .await?;
                    continue;
                }
                StreamUpdate::Finalized { slot } => {
                    self.finalize(slot, &mut finalized_through).await?;
                    continue;
                }
            };

            if let Some(watermark) = watermark
                && slot <= watermark
            {
                // The provider broke the transactions-before-status ordering.
                // The events below still persist (idempotent writes), but a
                // crash before they flush would lose them: resume starts past
                // their slot.
                tracing::warn!(
                    %slot,
                    %watermark,
                    "transaction arrived for an already flushed slot"
                );
            }

            let buffer = pending.entry(slot).or_default();
            match self.decode(*inner, slot, signature) {
                Ok(events) => {
                    tracing::debug!(slot = %slot, event_count = events.len(), "decoded events");
                    buffer.events.extend(events);
                }
                // Recovery replays the whole transaction by signature and
                // persists its events then, idempotent writes absorb any
                // overlap with a re-streamed delivery.
                Err(DecodeFailed) => buffer.dead_letters.push(signature),
            }
        }
        // The stream ended before these buffers' confirmed statuses arrived,
        // so they may be missing transactions: flush without advancing the
        // watermark, the reconnect replays their slots.
        for (slot, buffer) in pending {
            self.flush_slot(slot, buffer, false).await?;
        }
        Ok(())
    }

    /// Advance the finalized watermark to `slot`, first auditing the rows
    /// that finalization would freeze: every transaction indexed in the
    /// newly final range must still exist on chain, and one that vanished
    /// was rolled back, so its rows are reverted in the same SQL transaction
    /// that advances the watermark. An audit RPC failure leaves the
    /// watermark untouched, the next finalized status retries the range.
    async fn finalize(
        &self,
        slot: Slot,
        finalized_through: &mut Option<Slot>,
    ) -> Result<(), PersistenceError> {
        let after = match *finalized_through {
            Some(after) => after,
            // First finalized status since boot: resume the audit from the
            // persisted watermark, or from this very slot on a fresh
            // database, where nothing older was indexed.
            None => self.persistence.finalized_slot().await?.unwrap_or(slot),
        };
        if slot <= after {
            *finalized_through = Some(after);
            return Ok(());
        }
        let signatures = self.persistence.unfinalized_signatures(after, slot).await?;
        let vanished = if signatures.is_empty() {
            Vec::new()
        } else {
            match self.rpc.known_signatures(&signatures).await {
                Ok(known) => signatures
                    .into_iter()
                    .zip(known)
                    .filter_map(|(signature, known)| (!known).then_some(signature))
                    .collect(),
                Err(err) => {
                    tracing::warn!(?err, "signature audit failed, finalization delayed");
                    *finalized_through = Some(after);
                    return Ok(());
                }
            }
        };
        if vanished.is_empty() {
            self.persistence.write_finalized_slot(slot).await?;
        } else {
            tracing::warn!(?vanished, "rolled-back transactions reverted");
            self.persistence.finalize_through(slot, &vanished).await?;
        }
        *finalized_through = Some(slot);
        Ok(())
    }

    /// Flush every buffer at or below the confirmed slot, then advance the
    /// watermark to it: the slot's transactions all arrived before its
    /// status, and quiet slots below it have nothing to wait for.
    async fn flush_confirmed(
        &self,
        pending: &mut BTreeMap<Slot, SlotBuffer>,
        confirmed: Slot,
        watermark: &mut Option<Slot>,
    ) -> Result<(), PersistenceError> {
        while let Some(entry) = pending.first_entry() {
            if *entry.key() > confirmed {
                break;
            }
            let (slot, buffer) = entry.remove_entry();
            self.flush_slot(slot, buffer, true).await?;
        }
        if watermark.is_none_or(|watermark| watermark < confirmed) {
            self.persistence.write_last_indexed_slot(confirmed).await?;
            *watermark = Some(confirmed);
        }
        Ok(())
    }

    /// Persist one slot's batch. Dead letters go first: once the last
    /// indexed slot passes a slot it is never replayed wholesale, so its
    /// replay markers must already be durable. Events and the slot advance
    /// ride one call so the adapter can apply both in one SQL transaction. A
    /// slot cut off by the stream end (`complete = false`) keeps the last
    /// indexed slot behind itself.
    async fn flush_slot(
        &self,
        slot: Slot,
        buffer: SlotBuffer,
        complete: bool,
    ) -> Result<(), PersistenceError> {
        for signature in buffer.dead_letters {
            self.persistence
                .record_decode_failure(signature, slot)
                .await?;
        }
        let last_indexed = if complete {
            slot
        } else {
            Slot(u64::from(slot).saturating_sub(1))
        };
        if buffer.events.is_empty() {
            if complete {
                self.persistence
                    .write_last_indexed_slot(last_indexed)
                    .await?;
            }
        } else {
            self.persistence
                .persist_events(buffer.events, last_indexed)
                .await?;
        }
        Ok(())
    }

    /// Decode one transaction's tracked instructions into domain events.
    /// `Err` means the transaction failed to decode and must be dead-lettered
    /// whole. The settlement half runs through the pure [`decode_settlement`],
    /// the SolFlow half is a stub.
    #[tracing::instrument(skip_all, fields(slot = %slot, signature = %signature))]
    fn decode(
        &self,
        tx: SubscribeUpdateTransactionInfo,
        slot: Slot,
        signature: Signature,
    ) -> Result<Vec<DecodedEvent>, DecodeFailed> {
        // `meta` carries whether the transaction succeeded, so without it there
        // is no way to tell, and emitting events for a transaction that
        // may have reverted is the failure this guard exists to
        // prevent. Dead-letter it instead of skipping: replay
        // re-fetches by signature, and `getTransaction` returns the
        // meta.
        let Some(meta) = tx.meta.as_ref() else {
            tracing::warn!("transaction update without meta");
            return Err(DecodeFailed);
        };

        // A failed Solana transaction rolls back every account write, so no
        // state-changing event may be emitted for it. Failed transactions are
        // delivered on purpose (the revert is an attribution signal), and no
        // event models the revert.
        if meta.err.is_some() {
            tracing::debug!("transaction reverted, skipping");
            return Ok(Vec::new());
        }

        let instructions =
            relevant_instructions(&tx, &self.settlement_program, self.solflow_program.as_ref());
        if instructions.is_empty() {
            return Ok(Vec::new());
        }

        // `relevant_instructions` reconstructs the account list internally to
        // resolve program ids; rebuild it once here so the decode can resolve
        // account indices to pubkeys too.
        let account_keys = build_account_keys(&tx);
        let quote_id = memo_quote_id(&tx, &account_keys);
        let ctx = TxContext {
            slot,
            signature,
            account_keys,
            post_token_balances: tx
                .meta
                .map(|meta| meta.post_token_balances)
                .unwrap_or_default(),
        };

        let (settlement, solflow): (Vec<ResolvedInstruction>, Vec<ResolvedInstruction>) =
            instructions
                .into_iter()
                .partition(|instruction| instruction.program_id == self.settlement_program);

        let mut events = decode_settlement(&settlement, &ctx)?;
        // The memo names no order, so it counts only next to a single
        // creation.
        let mut creations = events.iter_mut().filter_map(|event| match event {
            SettlementEvent::OrderCreated(created) => Some(created),
            _ => None,
        });
        if let (Some(created), None) = (creations.next(), creations.next()) {
            created.quote_id = quote_id;
        }

        for instruction in &solflow {
            self.decode_solflow(instruction);
        }

        Ok(events.into_iter().map(DecodedEvent::Settlement).collect())
    }

    /// TODO: decode the SolFlow instruction data. The on-chain program does not
    /// exist yet.
    fn decode_solflow(&self, instruction: &ResolvedInstruction) {
        tracing::debug!(
            instruction_index = instruction.instruction_index,
            "sol_flow instruction decode not implemented"
        );
    }
}

/// One slot's accumulated output, flushed when its confirmed status
/// arrives.
#[derive(Default)]
struct SlotBuffer {
    events: Vec<DecodedEvent>,
    /// Transactions that failed to decode, dead-lettered at flush time.
    dead_letters: Vec<Signature>,
}

/// At least one instruction of the transaction failed to decode. None of the
/// transaction's events persist: its effects are not independent of each
/// other, so the dead-letter replay restores them all at once instead of
/// leaving half a transaction visible.
#[derive(Debug, PartialEq, Eq)]
struct DecodeFailed;

/// Decode the settlement-program instructions of one transaction into domain
/// events. `Err` means at least one instruction failed to decode and the
/// whole transaction must be dead-lettered, every instruction is still
/// scanned so each failure gets logged.
///
/// Pure: every tx-level input arrives through `ctx`. `instructions` must be
/// the transaction's settlement-program instructions, in execution order.
fn decode_settlement(
    instructions: &[ResolvedInstruction],
    ctx: &TxContext,
) -> Result<Vec<SettlementEvent>, DecodeFailed> {
    let mut events = Vec::new();
    let mut decode_failed = false;

    // Instructions decodable on their own, without tx-level pairing.
    for instruction in instructions {
        let Ok((discriminator, _)) = recover_discriminator(&instruction.data) else {
            decode_failed = true;
            // Warn, not debug: this dead-letters the transaction, so it needs
            // to be findable in the logs alongside the row.
            tracing::warn!(
                instruction_index = instruction.instruction_index,
                err = %DecodeError::UnknownDiscriminator,
                "settlement instruction with an unknown discriminator, skipping"
            );
            continue;
        };
        // A landed (non-reverted) transaction carries valid instruction data,
        // so a decode failure here means a decoder bug or an
        // unannounced program layout change, not a normal case. Surface
        // it as a warning and set the failure flag so the transaction
        // is dead-lettered.
        let decoded = match discriminator {
            SettlementInstruction::CreateOrder => {
                decode_order_created(instruction, ctx).map(|event| vec![event])
            }
            SettlementInstruction::CreateSettlementOwnedOrder => {
                decode_settlement_owned_order_created(instruction, ctx).map(|event| vec![event])
            }
            SettlementInstruction::CancelOrder => decode_order_cancelled(instruction, ctx),
            SettlementInstruction::CreateBuffer => {
                decode_buffers_created(instruction, &ctx.account_keys)
            }
            // Paired below, once both halves of the settlement are in hand.
            SettlementInstruction::BeginSettle | SettlementInstruction::FinalizeSettle => {
                Ok(Vec::new())
            }
            // No domain event: `Initialize` bootstraps program state,
            // `ReclaimBuffer` recovers rent, `WithdrawNativeSol` withdraws
            // lamports from the native SOL buffer, and `TransferAuthority` plus
            // `AddSolver`/`RemoveSolver` manage program governance, none
            // touching order state.
            // TODO: map `ReclaimOrder` to `OrderClosed`.
            SettlementInstruction::Initialize
            | SettlementInstruction::ReclaimOrder
            | SettlementInstruction::ReclaimBuffer
            | SettlementInstruction::WithdrawNativeSol
            | SettlementInstruction::TransferAuthority
            | SettlementInstruction::AddSolver
            | SettlementInstruction::RemoveSolver => Ok(Vec::new()),
        };
        match decoded {
            Ok(decoded_events) => events.extend(decoded_events),
            Err(err) => {
                decode_failed = true;
                tracing::warn!(
                        instruction_index = instruction.instruction_index,
                    %err,
                    "failed to decode settlement instruction"
                );
            }
        }
    }

    // A `BeginSettle` plus the `FinalizeSettle` it names make one
    // `SettlementFinalized`; pairing needs the whole transaction.
    events.extend(decode_settlements_finalized(
        instructions,
        ctx,
        &mut decode_failed,
    ));
    if decode_failed {
        return Err(DecodeFailed);
    }
    Ok(events)
}

/// `CreateOrder` -> `OrderCreated`. The parser recovers the encoded order
/// intent and the accounts, and the intent's hash is the order UID. The event
/// carries the whole intent: for orders placed directly on chain the indexer
/// is the only writer of the `solana.orders` row.
fn decode_order_created(
    instruction: &ResolvedInstruction,
    ctx: &TxContext,
) -> Result<SettlementEvent, DecodeError> {
    let accounts = instruction_account_keys(instruction, &ctx.account_keys)?;
    let input = CreateOrderInput::parse(&instruction.data, &accounts)
        .map_err(|_| DecodeError::SchemaMismatch)?;
    order_created(
        &input.intent_bytes,
        *input.created_by,
        *input.order_pda,
        ctx,
    )
}

/// `CreateSettlementOwnedOrder` -> `OrderCreated`, like `CreateOrder`. The
/// program forces the intent's owner to the settlement state PDA: these orders
/// sell fees held in a buffer.
fn decode_settlement_owned_order_created(
    instruction: &ResolvedInstruction,
    ctx: &TxContext,
) -> Result<SettlementEvent, DecodeError> {
    let accounts = instruction_account_keys(instruction, &ctx.account_keys)?;
    let input = CreateSettlementOwnedOrderInput::parse(&instruction.data, &accounts)
        .map_err(|_| DecodeError::SchemaMismatch)?;
    order_created(
        &input.intent_bytes,
        *input.created_by,
        *input.order_pda,
        ctx,
    )
}

/// `CancelOrder` -> `OrderCancelled`. Intent bytes on the wire mean the
/// program created the order already cancelled, so the creation is emitted
/// first.
fn decode_order_cancelled(
    instruction: &ResolvedInstruction,
    ctx: &TxContext,
) -> Result<Vec<SettlementEvent>, DecodeError> {
    let accounts = instruction_account_keys(instruction, &ctx.account_keys)?;
    let input = CancelOrderInput::parse(&instruction.data, &accounts)
        .map_err(|_| DecodeError::SchemaMismatch)?;
    let mut events = Vec::with_capacity(2);
    if let Some(intent_bytes) = &input.intent_bytes {
        events.push(order_created(
            intent_bytes,
            *input.created_by,
            *input.order_pda,
            ctx,
        )?);
    }
    events.push(SettlementEvent::OrderCancelled {
        signature: ctx.signature,
        order_pda: *input.order_pda,
    });
    Ok(events)
}

/// The `OrderCreated` an intent on the wire describes. Its hash is the UID.
fn order_created(
    intent_bytes: &[u8; EncodedOrderIntent::SIZE],
    created_by: Pubkey,
    order_pda: Pubkey,
    ctx: &TxContext,
) -> Result<SettlementEvent, DecodeError> {
    let intent = OrderIntent::try_from(intent_bytes).map_err(|_| DecodeError::SchemaMismatch)?;
    let uid = hash_bytes(intent_bytes);
    let (buy_mint, buy_token_account) = intent.buy.encode();
    Ok(SettlementEvent::OrderCreated(Box::new(CreatedOrder {
        signature: ctx.signature,
        order_uid: OrderUid(uid.to_bytes()),
        owner: to_sdk_pubkey(intent.owner),
        created_by,
        order_pda,
        sell_token_account: to_sdk_pubkey(intent.sell.token_account),
        sell_mint: to_sdk_pubkey(intent.sell.mint),
        buy_token_account: to_sdk_pubkey(buy_token_account),
        buy_mint: to_sdk_pubkey(buy_mint),
        sell_amount: intent.sell_amount.get(),
        buy_amount: intent.buy_amount.get(),
        valid_to: intent.valid_to,
        kind: match intent.flags.kind {
            InterfaceOrderKind::Sell => OrderKind::Sell,
            InterfaceOrderKind::Buy => OrderKind::Buy,
        },
        partially_fillable: intent.flags.partially_fillable,
        app_data: intent.app_data,
        quote_id: None,
    })))
}

/// `CreateBuffer` -> one `BufferCreated` per created buffer. The parser
/// exposes the created buffers as typed accounts, and the event's token is
/// each buffer's mint.
fn decode_buffers_created(
    instruction: &ResolvedInstruction,
    account_keys: &[Pubkey],
) -> Result<Vec<SettlementEvent>, DecodeError> {
    let accounts = instruction_account_keys(instruction, account_keys)?;
    let input = CreateBufferInput::parse(&instruction.data, &accounts)
        .map_err(|_| DecodeError::SchemaMismatch)?;
    Ok(input
        .buffers()
        .map(|buffer| SettlementEvent::BufferCreated {
            token: *buffer.mint,
        })
        .collect())
}

/// Pair each `BeginSettle` with the `FinalizeSettle` it names and emit one
/// `SettlementFinalized` per pair.
///
/// Pairing is by index: a parsed `BeginSettle` carries the top-level
/// instruction index of its `FinalizeSettle` (`finalize_ix_index`), which must
/// match a `FinalizeSettle` present in the same transaction. It is independent
/// of the two instructions' relative order. A pair that cannot be decoded (a
/// parse failure, unresolvable account keys, or a `BeginSettle` whose named
/// `FinalizeSettle` is missing) sets `decode_failed` and emits nothing.
fn decode_settlements_finalized(
    instructions: &[ResolvedInstruction],
    ctx: &TxContext,
    decode_failed: &mut bool,
) -> Vec<SettlementEvent> {
    let mut events = Vec::new();
    'process_instructions: for begin in instructions {
        let Ok((SettlementInstruction::BeginSettle, _)) = recover_discriminator(&begin.data) else {
            continue;
        };
        let begin_accounts = match instruction_account_keys(begin, &ctx.account_keys) {
            Ok(accounts) => accounts,
            Err(err) => {
                *decode_failed = true;
                tracing::warn!(
                        instruction_index = begin.instruction_index,
                    %err,
                    "BeginSettle account resolution failed, skipping"
                );
                continue;
            }
        };
        let begin_input = match BeginSettleInput::parse(&begin.data, &begin_accounts) {
            Ok(input) => input,
            Err(err) => {
                *decode_failed = true;
                tracing::warn!(
                        instruction_index = begin.instruction_index,
                    %err,
                    "BeginSettle did not match the expected layout, skipping"
                );
                continue;
            }
        };

        // The named `FinalizeSettle` must actually be present in this tx.
        let Some(finalize) = instructions.iter().find(|instruction| {
            instruction.instruction_index == u32::from(begin_input.finalize_ix_index)
                && matches!(
                    recover_discriminator(&instruction.data),
                    Ok((SettlementInstruction::FinalizeSettle, _))
                )
        }) else {
            *decode_failed = true;
            tracing::warn!(
                instruction_index = begin.instruction_index,
                finalize_ix_index = begin_input.finalize_ix_index,
                "BeginSettle without a paired FinalizeSettle in the tx, skipping"
            );
            continue;
        };
        let finalize_accounts = match instruction_account_keys(finalize, &ctx.account_keys) {
            Ok(accounts) => accounts,
            Err(err) => {
                *decode_failed = true;
                tracing::warn!(
                        instruction_index = finalize.instruction_index,
                    %err,
                    "FinalizeSettle account resolution failed, skipping"
                );
                continue;
            }
        };
        let finalize_input = match FinalizeSettleInput::parse(&finalize.data, &finalize_accounts) {
            Ok(input) => input,
            Err(err) => {
                *decode_failed = true;
                tracing::warn!(
                            instruction_index = finalize.instruction_index,
                    %err,
                    "FinalizeSettle did not match the expected layout, skipping"
                );
                continue;
            }
        };
        // Orders and finalize pushes are positionally aligned: `BeginSettle`
        // enforces exactly one push per order, both sorted by order PDA, so
        // order `i` is paid by push `i`. A count mismatch breaks that
        // invariant, so the pair cannot be decoded.
        let order_count = begin_input.orders.iter().count();
        let push_count = finalize_input.pushes.iter().count();
        if order_count != push_count {
            *decode_failed = true;
            tracing::warn!(
                instruction_index = begin.instruction_index,
                order_count,
                push_count,
                "order and push counts differ, skipping the settlement pair"
            );
            continue;
        }

        let mut trades = Vec::with_capacity(order_count);
        for (order, amount_received_delta) in begin_input
            .orders
            .iter()
            .zip(finalize_input.pushes.iter().map(|push| push.amount))
        {
            // Sell-side pull total, little-endian on the wire. An overflowing
            // sum cannot be a real settlement, so it invalidates the pair.
            let sum = order.amounts.iter().try_fold(0u64, |acc, amount| {
                acc.checked_add(u64::from_le_bytes(*amount))
            });
            let Some(amount_withdrawn_delta) = sum else {
                *decode_failed = true;
                tracing::warn!(
                    instruction_index = begin.instruction_index,
                    "pull amounts overflow u64, skipping the settlement pair"
                );
                continue 'process_instructions;
            };
            trades.push(TradeDelta {
                order_pda: *order.order_pda,
                amount_withdrawn_delta,
                amount_received_delta,
            });
        }

        events.push(SettlementEvent::SettlementFinalized(FinalizedSettlement {
            auction_id: begin_input.auction_id,
            // The signer `BeginSettle` names, which the program requires to
            // be registered. The transaction fee payer may be someone else.
            solver: *begin_input.solver_account,
            tx_signature: ctx.signature,
            slot: ctx.slot,
            instruction_index: begin.instruction_index,
            trades,
        }));
    }
    events
}

/// Resolve an instruction's account-list indices to their pubkeys, in order, so
/// the interface parser can read them positionally. Fails if any index is out
/// of range against the transaction's account list.
fn instruction_account_keys(
    instruction: &ResolvedInstruction,
    account_keys: &[Pubkey],
) -> Result<Vec<Pubkey>, DecodeError> {
    instruction
        .accounts
        .iter()
        .map(|&index| {
            account_keys.get(usize::from(index)).copied().ok_or(
                DecodeError::AccountIndexOutOfRange {
                    index,
                    len: account_keys.len(),
                },
            )
        })
        .collect()
}

/// Bridge a `settlement_interface` pubkey to the indexer's `solana_sdk` pubkey.
/// The two crates pin different `solana-pubkey` majors, so the types differ and
/// a byte round-trip is the conversion.
fn to_sdk_pubkey(pubkey: InterfacePubkey) -> Pubkey {
    Pubkey::new_from_array(pubkey.to_bytes())
}

/// The transaction's full account list that instruction indices resolve
/// against: static keys, then ALT-loaded writable addresses, then readonly, in
/// that order. A wrong-length key becomes the zero pubkey to keep the indices
/// aligned, so it does not match a tracked program.
fn build_account_keys(tx: &SubscribeUpdateTransactionInfo) -> Vec<Pubkey> {
    let static_keys = tx
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.message.as_ref())
        .map(|message| message.account_keys.as_slice())
        .unwrap_or_default();
    let (writable, readonly) = tx
        .meta
        .as_ref()
        .map(|meta| {
            (
                meta.loaded_writable_addresses.as_slice(),
                meta.loaded_readonly_addresses.as_slice(),
            )
        })
        .unwrap_or_default();
    static_keys
        .iter()
        .chain(writable)
        .chain(readonly)
        .map(|key| Pubkey::try_from(key.as_slice()).unwrap_or_default())
        .collect()
}

/// A top-level or inner (CPI) instruction with its position, before its program
/// and account indices are resolved to pubkeys.
struct RawInstruction<'a> {
    /// Top-level instruction index. For a CPI, the top-level instruction it
    /// runs under.
    instruction_index: u32,
    /// Path within the top-level instruction's CPI tree (see
    /// `ResolvedInstruction::inner_ix_path`). Empty for a top-level
    /// instruction.
    inner_ix_path: Vec<u8>,
    /// Index of the invoked program in the account list.
    program_id_index: u32,
    /// Account-list indices of the accounts the instruction touches.
    account_indices: &'a [u8],
    /// Raw instruction data.
    data: &'a [u8],
}

impl RawInstruction<'_> {
    /// Resolve the program against `account_keys`, keeping the instruction only
    /// if that program is the settlement or SolFlow program. The `accounts`
    /// field keeps the raw account-list indices, resolving them to pubkeys is
    /// left to the decode step. Returns `None` if the program is untracked or
    /// its index is out of range.
    fn resolve_protocol_instruction(
        self,
        account_keys: &[Pubkey],
        settlement_program: &Pubkey,
        solflow_program: Option<&Pubkey>,
    ) -> Option<ResolvedInstruction> {
        let program_id = *account_keys.get(self.program_id_index as usize)?;
        if program_id != *settlement_program && Some(&program_id) != solflow_program {
            return None;
        }
        Some(ResolvedInstruction {
            program_id,
            data: Bytes::copy_from_slice(self.data),
            accounts: self.account_indices.to_vec(),
            instruction_index: self.instruction_index,
            inner_ix_path: self.inner_ix_path,
        })
    }
}

/// The quote id the transaction's memo names: the id of its one memo
/// starting with [`QUOTE_MEMO_PREFIX`], top-level or emitted through a CPI.
/// `None` without such a memo, with several, or when no decimal id that fits
/// follows the prefix.
fn memo_quote_id(tx: &SubscribeUpdateTransactionInfo, account_keys: &[Pubkey]) -> Option<i64> {
    let top_level = tx
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.message.as_ref())
        .map(|message| message.instructions.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|instruction| (instruction.program_id_index, &instruction.data));
    let inner = tx
        .meta
        .as_ref()
        .map(|meta| meta.inner_instructions.as_slice())
        .unwrap_or_default()
        .iter()
        .flat_map(|group| &group.instructions)
        .map(|instruction| (instruction.program_id_index, &instruction.data));
    let mut ids = top_level
        .chain(inner)
        .filter(|(program, _)| {
            account_keys
                .get(*program as usize)
                .is_some_and(|key| MEMO_PROGRAMS.contains(key))
        })
        .filter_map(|(_, data)| {
            std::str::from_utf8(data)
                .ok()?
                .strip_prefix(QUOTE_MEMO_PREFIX)
        });
    let id = ids.next()?;
    if ids.next().is_some() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// Solana caps the instruction stack at height 5 (top-level = height 1), so a
/// CPI path is at most 4 deep. Clamping to it guards against a corrupt
/// `stack_height` forcing a huge allocation.
const MAX_CPI_DEPTH: usize = 4;

/// Resolve every instruction against `account_keys` and keep only those whose
/// program is the settlement or SolFlow program, where settlement is often
/// reached only as a CPI. A top-level instruction and its inner instructions
/// are filtered independently, so a top-level call to an untracked program is
/// dropped while a settlement CPI nested under it is still kept. Instructions
/// are returned in on-chain execution order: each top-level instruction is
/// followed by the inner (CPI) instructions it triggered.
fn relevant_instructions(
    tx: &SubscribeUpdateTransactionInfo,
    settlement_program: &Pubkey,
    solflow_program: Option<&Pubkey>,
) -> Vec<ResolvedInstruction> {
    let account_keys = build_account_keys(tx);
    let top_level = tx
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.message.as_ref())
        .map(|message| message.instructions.as_slice())
        .unwrap_or_default();
    let inner_groups = tx
        .meta
        .as_ref()
        .map(|meta| meta.inner_instructions.as_slice())
        .unwrap_or_default();

    let mut resolved = Vec::new();
    for (index, ix) in top_level.iter().enumerate() {
        let instruction_index = index as u32;
        let top = RawInstruction {
            instruction_index,
            inner_ix_path: Vec::new(),
            program_id_index: ix.program_id_index,
            account_indices: &ix.accounts,
            data: &ix.data,
        };
        if let Some(resolved_ix) =
            top.resolve_protocol_instruction(&account_keys, settlement_program, solflow_program)
        {
            resolved.push(resolved_ix);
        }

        let Some(group) = inner_groups
            .iter()
            .find(|group| group.index == instruction_index)
        else {
            continue;
        };

        // `group.instructions` is a depth-first, execution-ordered flat list of
        // every CPI under this top-level instruction, across all nesting
        // levels. `stack_height` is the only per-CPI depth signal (2 =
        // a direct CPI, 3 = a CPI that one made, ...), so rebuild the
        // sibling position at each level from it. A dropped (untracked)
        // inner still advances the counter, so kept siblings keep their
        // true position. A missing stack_height (pre-Solana-1.14.6
        // data) falls back to depth 1.
        let mut path: Vec<u8> = Vec::new();
        for inner in &group.instructions {
            let depth = inner
                .stack_height
                .map(|height| height.saturating_sub(1) as usize)
                .unwrap_or(1)
                .clamp(1, MAX_CPI_DEPTH);
            if depth > path.len() {
                path.resize(depth, 0);
            } else {
                path.truncate(depth);
                if let Some(last) = path.last_mut() {
                    *last = last.saturating_add(1);
                }
            }
            let raw = RawInstruction {
                instruction_index,
                inner_ix_path: path.clone(),
                program_id_index: inner.program_id_index,
                account_indices: &inner.accounts,
                data: &inner.data,
            };
            if let Some(resolved_ix) =
                raw.resolve_protocol_instruction(&account_keys, settlement_program, solflow_program)
            {
                resolved.push(resolved_ix);
            }
        }
    }
    resolved
}

mod backfill;
mod replay;

#[cfg(test)]
mod tests;
