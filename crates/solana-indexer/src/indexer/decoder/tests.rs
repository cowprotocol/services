use {
    super::{DecodeFailed, Decoder, build_account_keys, decode_settlement, relevant_instructions},
    crate::{
        indexer::ingester::Ingester,
        persistence::Postgres,
        types::{
            Signature,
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
            tx::TxContext,
            wire::{
                CompiledInstruction,
                InnerInstruction,
                InnerInstructions,
                Message,
                SlotStatus,
                SubscribeUpdate,
                SubscribeUpdateSlot,
                SubscribeUpdateTransaction,
                SubscribeUpdateTransactionInfo,
                Transaction,
                TransactionError,
                TransactionStatusMeta,
                UpdateOneof,
            },
        },
    },
    base64::Engine,
    bytes::Bytes,
    cow_settlement_interface::{
        Pubkey as InterfacePubkey,
        SettlementInstruction,
        data::intent::{Asset, Flags, OrderIntent, OrderKind as IntentOrderKind, TokenAsset},
        pda::{order::find_order_pda, state::find_state_pda},
    },
    cow_solana_rpc::{Mocks, RpcRequest, SolanaRPC},
    futures::StreamExt,
    solana_sdk::pubkey::Pubkey,
    std::{
        num::NonZeroU64,
        sync::{Arc, atomic::AtomicU64},
    },
};

fn pubkey(n: u8) -> Pubkey {
    Pubkey::new_from_array([n; 32])
}

/// Compile client-built instructions into the proto transaction shape: the
/// account list starts with the fee payer, then every referenced key in
/// encounter order.
fn tx_from_instructions(
    payer: Pubkey,
    instructions: &[cow_settlement_interface::Instruction],
) -> SubscribeUpdateTransactionInfo {
    let mut keys = vec![payer];
    let index_of = |keys: &mut Vec<Pubkey>, key: Pubkey| -> u8 {
        if let Some(index) = keys.iter().position(|k| *k == key) {
            return u8::try_from(index).unwrap();
        }
        keys.push(key);
        u8::try_from(keys.len() - 1).unwrap()
    };
    let compiled = instructions
        .iter()
        .map(|instruction| CompiledInstruction {
            program_id_index: u32::from(index_of(&mut keys, instruction.program_id)),
            accounts: instruction
                .accounts
                .iter()
                .map(|meta| index_of(&mut keys, meta.pubkey))
                .collect(),
            data: instruction.data.clone(),
        })
        .collect();
    tx_info(keys, vec![], vec![], compiled, vec![])
}

fn key_bytes(key: Pubkey) -> Vec<u8> {
    key.to_bytes().to_vec()
}

fn inner(
    program_id_index: u32,
    accounts: Vec<u8>,
    data: Vec<u8>,
    stack_height: Option<u32>,
) -> InnerInstruction {
    InnerInstruction {
        program_id_index,
        accounts,
        data,
        stack_height,
    }
}

/// Build a transaction-update fixture: static account keys, ALT-loaded writable
/// and readonly addresses, top-level instructions, and inner-instruction
/// groups.
fn tx_info(
    account_keys: Vec<Pubkey>,
    loaded_writable: Vec<Pubkey>,
    loaded_readonly: Vec<Pubkey>,
    instructions: Vec<CompiledInstruction>,
    inner_instructions: Vec<InnerInstructions>,
) -> SubscribeUpdateTransactionInfo {
    SubscribeUpdateTransactionInfo {
        transaction: Some(Transaction {
            message: Some(Message {
                account_keys: account_keys.into_iter().map(key_bytes).collect(),
                instructions,
                ..Default::default()
            }),
            ..Default::default()
        }),
        meta: Some(TransactionStatusMeta {
            inner_instructions,
            loaded_writable_addresses: loaded_writable.into_iter().map(key_bytes).collect(),
            loaded_readonly_addresses: loaded_readonly.into_iter().map(key_bytes).collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// One realistic transaction: settlement reached only via a CPI, an untracked
/// program that must be dropped, and ALT-loaded programs so the account-list
/// order is exercised.
#[test]
fn resolves_settlement_and_solflow_across_top_level_and_cpi() {
    let (settlement, solflow, router) = (pubkey(1), pubkey(2), pubkey(9));
    let (acct_a, acct_b) = (pubkey(3), pubkey(4));
    // Full list: [router(0), acct_a(1)] ++ [settlement(2)] ++ [solflow(3),
    // acct_b(4)]
    let tx = tx_info(
        vec![router, acct_a],
        vec![settlement],
        vec![solflow, acct_b],
        // top-level: a router call (dropped) then a solflow call (kept, index
        // 1)
        vec![
            CompiledInstruction {
                program_id_index: 0,
                accounts: vec![1],
                data: vec![0],
            },
            CompiledInstruction {
                program_id_index: 3,
                accounts: vec![1, 4],
                data: vec![1, 2, 3],
            },
        ],
        // settlement invoked as a CPI under top-level instruction 0
        vec![InnerInstructions {
            index: 0,
            instructions: vec![inner(2, vec![1], vec![7], None)],
        }],
    );

    // The ALT indices (2, 3) only resolve if the three regions are concatenated
    // static, then writable, then readonly.
    assert_eq!(
        build_account_keys(&tx),
        vec![router, acct_a, settlement, solflow, acct_b]
    );

    let relevant = relevant_instructions(&tx, &settlement, Some(&solflow));

    // Execution order: top-level 0's settlement CPI runs before top-level 1's
    // solflow call. The router at top-level 0 is dropped.
    assert_eq!(relevant.len(), 2);

    assert_eq!(relevant[0].program_id, settlement);
    assert_eq!(relevant[0].instruction_index, 0);
    assert_eq!(relevant[0].inner_ix_path, vec![0]);
    assert_eq!(relevant[0].accounts, vec![1]);
    assert_eq!(relevant[0].data, Bytes::from(vec![7]));

    assert_eq!(relevant[1].program_id, solflow);
    assert_eq!(relevant[1].instruction_index, 1);
    assert!(relevant[1].inner_ix_path.is_empty());
    assert_eq!(relevant[1].accounts, vec![1, 4]);
    assert_eq!(relevant[1].data, Bytes::from(vec![1, 2, 3]));
}

/// A program index that does not resolve to a tracked program is dropped
/// (out of range, or a wrong-length key that becomes the zero pubkey). Account
/// indices are carried through unresolved, so a bad one does not drop the
/// instruction here.
#[test]
fn unresolvable_programs_dropped_account_indices_carried_through() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    // Account list: [settlement(0), <5-byte key -> zero pubkey>(1)].
    let tx = SubscribeUpdateTransactionInfo {
        transaction: Some(Transaction {
            message: Some(Message {
                account_keys: vec![key_bytes(settlement), vec![1, 2, 3, 4, 5]],
                instructions: vec![
                    // program index 9 is out of range -> dropped
                    CompiledInstruction {
                        program_id_index: 9,
                        accounts: vec![0],
                        data: vec![0],
                    },
                    // program index 1 is the zeroed bad key -> untracked,
                    // dropped
                    CompiledInstruction {
                        program_id_index: 1,
                        accounts: vec![0],
                        data: vec![0],
                    },
                    // settlement, with an out-of-range account index carried
                    // as-is
                    CompiledInstruction {
                        program_id_index: 0,
                        accounts: vec![5],
                        data: vec![7],
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };

    assert_eq!(build_account_keys(&tx), vec![settlement, Pubkey::default()]);

    let relevant = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(relevant.len(), 1);
    assert_eq!(relevant[0].program_id, settlement);
    assert_eq!(relevant[0].instruction_index, 2);
    assert_eq!(relevant[0].accounts, vec![5]);
}

/// CPIs nest deeper than one level. `stack_height` drives the per-level path,
/// and a dropped (untracked) inner still advances the sibling counter, so kept
/// siblings keep their true position.
#[test]
fn inner_ix_path_tracks_cpi_nesting_depth() {
    let (settlement, solflow, router, other) = (pubkey(1), pubkey(2), pubkey(9), pubkey(8));
    // static account list: [router(0), settlement(1), other(2), solflow(3),
    // acct(4)]
    let tx = tx_info(
        vec![router, settlement, other, solflow, pubkey(4)],
        vec![],
        vec![],
        // one top-level router call (dropped)
        vec![CompiledInstruction {
            program_id_index: 0,
            accounts: vec![4],
            data: vec![0],
        }],
        vec![InnerInstructions {
            index: 0,
            instructions: vec![
                inner(1, vec![4], vec![10], Some(2)), // settlement, depth 1 -> [0]     kept
                inner(2, vec![4], vec![11], Some(3)), // other,      depth 2 -> [0, 0]  dropped
                inner(1, vec![4], vec![12], Some(3)), // settlement, depth 2 -> [0, 1]  kept
                inner(3, vec![4], vec![13], Some(2)), // solflow,    depth 1 -> [1]     kept
            ],
        }],
    );

    let relevant = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(relevant.len(), 3);

    assert_eq!(relevant[0].program_id, settlement);
    assert_eq!(relevant[0].inner_ix_path, vec![0]);
    assert_eq!(relevant[0].data, Bytes::from(vec![10]));

    // the dropped depth-2 CPI still advanced the counter, so this sibling is
    // [0, 1]
    assert_eq!(relevant[1].program_id, settlement);
    assert_eq!(relevant[1].inner_ix_path, vec![0, 1]);
    assert_eq!(relevant[1].data, Bytes::from(vec![12]));

    // back to depth 1: the second direct CPI under the top-level
    assert_eq!(relevant[2].program_id, solflow);
    assert_eq!(relevant[2].inner_ix_path, vec![1]);
    assert_eq!(relevant[2].data, Bytes::from(vec![13]));
}

/// A corrupt `stack_height` from the stream must not drive an unbounded path
/// allocation: depth is clamped to `MAX_CPI_DEPTH`.
#[test]
fn corrupt_stack_height_is_clamped() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let tx = tx_info(
        vec![pubkey(9), settlement], // [router(0), settlement(1)]
        vec![],
        vec![],
        vec![CompiledInstruction {
            program_id_index: 0,
            accounts: vec![1],
            data: vec![0],
        }], // top-level router, dropped
        vec![InnerInstructions {
            index: 0,
            instructions: vec![inner(1, vec![1], vec![7], Some(10_000))],
        }],
    );

    let relevant = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(relevant.len(), 1);
    assert_eq!(relevant[0].program_id, settlement);
    // depth 9999 clamped to 4, so the path is bounded, not 9999 elements
    assert_eq!(relevant[0].inner_ix_path, vec![0, 0, 0, 0]);
}

fn signature(n: u8) -> Signature {
    Signature::from([n; 64])
}

/// A slot-status message in the proto envelope the ingester reads.
fn slot_status_update(slot: u64, status: SlotStatus) -> SubscribeUpdate {
    SubscribeUpdate {
        update_oneof: Some(UpdateOneof::Slot(SubscribeUpdateSlot {
            slot,
            status: status as i32,
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Wrap a transaction fixture in the proto envelope the ingester reads.
/// The geyser sender feeding a spawned pipeline, and the ingester and decoder
/// tasks reading from it.
type Pipeline = (
    tokio::sync::mpsc::Sender<Result<SubscribeUpdate, yellowstone_grpc_proto::tonic::Status>>,
    tokio::task::JoinHandle<Result<(), crate::indexer::ingester::Error>>,
    tokio::task::JoinHandle<Result<(), crate::types::errors::PersistenceError>>,
);

/// An ingester and decoder over a live channel, so a test can interleave
/// sends with database assertions. Dropping the sender ends the ingester with
/// the stream and the decoder drains behind it, so joining both tasks is the
/// guarantee that every write has landed.
fn spawn_pipeline(
    pool: &sqlx::PgPool,
    rpc: SolanaRPC,
    settlement: Pubkey,
    solflow: Option<Pubkey>,
) -> Pipeline {
    let (geyser_tx, mut geyser_rx) = tokio::sync::mpsc::channel(16);
    let geyser_stream = futures::stream::poll_fn(move |cx| geyser_rx.poll_recv(cx)).boxed();
    let (sender, receiver) = tokio::sync::mpsc::channel(16);
    let mut ingester = Ingester::new(geyser_stream, sender, Arc::new(AtomicU64::new(0)));
    let mut decoder = Decoder::new(
        Postgres::new(pool.clone()),
        rpc,
        receiver,
        settlement,
        solflow,
    );
    (
        geyser_tx,
        tokio::spawn(async move { ingester.run().await }),
        tokio::spawn(async move { decoder.run().await }),
    )
}

fn tx_update(slot: u64, info: SubscribeUpdateTransactionInfo) -> SubscribeUpdate {
    SubscribeUpdate {
        update_oneof: Some(UpdateOneof::Transaction(SubscribeUpdateTransaction {
            slot,
            transaction: Some(info),
        })),
        ..Default::default()
    }
}

/// Verifies the run loop drains buffered updates and returns Ok when the
/// sender drops. Event content is not asserted here: the persistence bodies
/// are no-ops, so nothing is observable through them. Decode output is
/// asserted directly in
/// `decode_wraps_settlement_events_as_decoded`.
/// Build a `CreateOrder` transaction fixture with the client crate. Returns
/// the tx and the full event its decode must produce. The account-list owner
/// (`pubkey(11)`) differs from the intent owner (`[0x11; 32]`) so callers can
/// pin that the event owner comes from the intent data, not the accounts.
fn create_order_tx() -> (SubscribeUpdateTransactionInfo, CreatedOrder) {
    let (instruction, expected) = create_order_parts();
    (tx_from_instructions(pubkey(9), &[instruction]), expected)
}

/// The intent behind [`create_order_parts`] and the cancellation test.
fn sample_intent() -> OrderIntent {
    OrderIntent {
        owner: InterfacePubkey::new_from_array([0x11; 32]),
        sell: TokenAsset {
            mint: InterfacePubkey::new_from_array([0x66; 32]),
            token_account: InterfacePubkey::new_from_array([0x33; 32]),
        },
        buy: Asset::TokenProgram(TokenAsset {
            mint: InterfacePubkey::new_from_array([0x55; 32]),
            token_account: InterfacePubkey::new_from_array([0x22; 32]),
        }),
        sell_amount: NonZeroU64::new(1_000).unwrap(),
        buy_amount: NonZeroU64::new(2_000).unwrap(),
        valid_to: 42,
        flags: Flags {
            kind: IntentOrderKind::Sell,
            partially_fillable: false,
        },
        app_data: [0x44; 32],
    }
}

/// The `CreateOrder` instruction and the event its decode must produce.
fn create_order_parts() -> (solana_sdk::instruction::Instruction, CreatedOrder) {
    let settlement = pubkey(1);
    let created_by = pubkey(12);
    let intent = sample_intent();
    let instruction = cow_settlement_client::instruction::CreateOrder {
        program_id: settlement,
        owner: pubkey(11),
        created_by,
        intent: &intent,
    }
    .into();
    let expected = CreatedOrder {
        signature: signature(6),
        order_uid: OrderUid(intent.uid().to_bytes()),
        owner: Pubkey::new_from_array([0x11; 32]),
        created_by,
        order_pda: find_order_pda(&settlement, &intent.uid()).0,
        sell_token_account: Pubkey::new_from_array([0x33; 32]),
        sell_mint: Pubkey::new_from_array([0x66; 32]),
        buy_token_account: Pubkey::new_from_array([0x22; 32]),
        buy_mint: Pubkey::new_from_array([0x55; 32]),
        sell_amount: 1_000,
        buy_amount: 2_000,
        valid_to: 42,
        kind: OrderKind::Sell,
        partially_fillable: false,
        app_data: [0x44; 32],
        quote_id: None,
    };
    (instruction, expected)
}

/// A creation transaction names its quote in a memo, `cow:quote:<id>`. The
/// id reaches the created order when the transaction holds one creation and
/// one such memo carrying a decimal id. Any other memo leaves the order
/// without an id and the decode intact.
#[tokio::test]
async fn decode_reads_the_quote_id_from_the_creation_memo() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let decoder = pure_decoder(settlement, solflow);
    let instruction = |program_id, data: &[u8]| solana_sdk::instruction::Instruction {
        program_id,
        accounts: vec![],
        data: data.to_vec(),
    };
    let quote_ids = |tx: SubscribeUpdateTransactionInfo| -> Vec<Option<i64>> {
        decoder
            .decode(tx, Slot(5), signature(6))
            .expect("a memo never fails the decode")
            .into_iter()
            .map(|event| match event {
                DecodedEvent::Settlement(SettlementEvent::OrderCreated(created)) => {
                    created.quote_id
                }
                other => panic!("unexpected event {other:?}"),
            })
            .collect()
    };
    let with_memos = |memos: &[&[u8]]| {
        let mut instructions: Vec<_> = memos
            .iter()
            .map(|memo| instruction(super::MEMO_PROGRAMS[0], memo))
            .collect();
        instructions.push(create_order_parts().0);
        tx_from_instructions(pubkey(9), &instructions)
    };

    assert_eq!(quote_ids(with_memos(&[b"cow:quote:42"])), [Some(42)]);
    assert_eq!(
        quote_ids(with_memos(&[b"gm", &[0xFF, 0xFE], b"cow:quote:42"])),
        [Some(42)]
    );
    let ignored: [&[&[u8]]; 9] = [
        &[],
        &[b"cow:quote:"],
        &[b"cow:quote:abc"],
        &[b"cow:quote:-1"],
        &[b"cow:quote:+1"],
        &[b"cow:quote:42 "],
        &[b"cow:quote:99999999999999999999"],
        &[b"cow:quote:42", b"cow:quote:43"],
        &[b"cow:quote:42", b"cow:quote:abc"],
    ];
    for memos in ignored {
        assert_eq!(quote_ids(with_memos(memos)), [None], "{memos:?}");
    }

    // Every Memo program version counts.
    for program in super::MEMO_PROGRAMS {
        let memo = tx_from_instructions(
            pubkey(9),
            &[
                instruction(program, b"cow:quote:42"),
                create_order_parts().0,
            ],
        );
        assert_eq!(quote_ids(memo), [Some(42)], "{program}");
    }

    // The same text under another program is no memo.
    let foreign = tx_from_instructions(
        pubkey(9),
        &[
            instruction(pubkey(7), b"cow:quote:42"),
            create_order_parts().0,
        ],
    );
    assert_eq!(quote_ids(foreign), [None]);

    // A memo a program emits through a CPI counts like a top-level one.
    let mut nested = with_memos(&[b"gm"]);
    nested.meta.as_mut().unwrap().inner_instructions = vec![InnerInstructions {
        index: 1,
        instructions: vec![inner(1, vec![], b"cow:quote:7".to_vec(), Some(2))],
    }];
    assert_eq!(quote_ids(nested), [Some(7)]);

    // Two creations: the memo cannot tell which order it names.
    let other_intent = OrderIntent {
        valid_to: 43,
        ..sample_intent()
    };
    let other: solana_sdk::instruction::Instruction =
        cow_settlement_client::instruction::CreateOrder {
            program_id: settlement,
            owner: pubkey(11),
            created_by: pubkey(12),
            intent: &other_intent,
        }
        .into();
    let two = tx_from_instructions(
        pubkey(9),
        &[
            instruction(super::MEMO_PROGRAMS[0], b"cow:quote:42"),
            create_order_parts().0,
            other,
        ],
    );
    assert_eq!(quote_ids(two), [None, None]);
}

/// `CancelOrder` carrying intent bytes created the order cancelled, so it
/// decodes to the creation followed by the cancellation. Without them only
/// the cancellation is emitted.
#[test]
fn cancel_order_decodes_to_the_cancellation() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (_, created) = create_order_parts();
    let intent = sample_intent();
    let cancelled = SettlementEvent::OrderCancelled {
        signature: signature(6),
        order_pda: find_order_pda(&settlement, &intent.uid()).0,
    };
    let creating: solana_sdk::instruction::Instruction =
        cow_settlement_client::instruction::CancelOrder {
            program_id: settlement,
            owner: pubkey(11),
            created_by: pubkey(12),
            intent: &intent,
        }
        .into();
    let existing: solana_sdk::instruction::Instruction =
        cow_settlement_client::instruction::cancel_order::CancelOutstandingOrder {
            program_id: settlement,
            owner: pubkey(11),
            created_by: pubkey(12),
            intent: &intent,
        }
        .into();

    for (instruction, expected) in [
        (
            creating,
            vec![
                SettlementEvent::OrderCreated(Box::new(created.clone())),
                cancelled.clone(),
            ],
        ),
        (existing, vec![cancelled.clone()]),
    ] {
        let tx = tx_from_instructions(pubkey(9), &[instruction]);
        let ctx = TxContext {
            slot: Slot(5),
            signature: signature(6),
            account_keys: build_account_keys(&tx),
            post_token_balances: vec![],
        };
        let instructions = relevant_instructions(&tx, &settlement, Some(&solflow));
        assert_eq!(decode_settlement(&instructions, &ctx), Ok(expected));
    }
}

/// `CreateSettlementOwnedOrder` decodes to the same creation as `CreateOrder`:
/// the authority signs in place of the owner, and the event's owner is the
/// state PDA the program requires the intent to name.
#[test]
fn settlement_owned_order_decodes_to_the_creation() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let state_pda = find_state_pda(&settlement).0;
    let intent = OrderIntent {
        owner: state_pda,
        ..sample_intent()
    };
    let created = CreatedOrder {
        order_uid: OrderUid(intent.uid().to_bytes()),
        owner: state_pda,
        order_pda: find_order_pda(&settlement, &intent.uid()).0,
        ..create_order_parts().1
    };
    let instruction: solana_sdk::instruction::Instruction =
        cow_settlement_client::instruction::CreateSettlementOwnedOrder {
            program_id: settlement,
            authority: pubkey(13),
            created_by: pubkey(12),
            intent: &intent,
        }
        .into();
    let tx = tx_from_instructions(pubkey(9), &[instruction]);
    let ctx = TxContext {
        slot: Slot(5),
        signature: signature(6),
        account_keys: build_account_keys(&tx),
        post_token_balances: vec![],
    };
    let instructions = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(
        decode_settlement(&instructions, &ctx),
        Ok(vec![SettlementEvent::OrderCreated(Box::new(created))])
    );
}

/// The RPC wire form of a signed transaction, as `getTransaction` returns it
/// with base64 encoding.
fn rpc_transaction_json(
    tx: &solana_sdk::transaction::VersionedTransaction,
    slot: u64,
) -> serde_json::Value {
    let bytes = wincode::serialize(tx).unwrap();
    serde_json::json!({
        "slot": slot,
        "transaction": [base64::prelude::BASE64_STANDARD.encode(bytes), "base64"],
        "meta": {
            "err": null,
            "status": { "Ok": null },
            "fee": 0u64,
            "preBalances": [],
            "postBalances": [],
            "innerInstructions": [],
            "logMessages": [],
            "preTokenBalances": [],
            "postTokenBalances": [],
            "rewards": []
        },
        "blockTime": null
    })
}

/// A signed transaction in the `VersionedTransaction` envelope `decode()`
/// returns, carrying a legacy message with the given instruction.
fn versioned_tx(
    instruction: solana_sdk::instruction::Instruction,
) -> solana_sdk::transaction::VersionedTransaction {
    let message = solana_sdk::message::Message::new_with_blockhash(
        &[instruction],
        Some(&pubkey(9)),
        &solana_sdk::hash::Hash::default(),
    );
    // As many signatures as the header demands, or `sanitize` rejects the
    // payload. The first doubles as the transaction signature.
    let signatures = vec![signature(6); usize::from(message.header.num_required_signatures)];
    solana_sdk::transaction::VersionedTransaction {
        signatures,
        message: solana_sdk::message::VersionedMessage::Legacy(message),
    }
}

/// An RPC-fetched transaction decodes to the same event as its streamed
/// form.
#[tokio::test]
async fn backfilled_transaction_decodes_like_the_streamed_one() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (instruction, expected) = create_order_parts();
    let tx = versioned_tx(instruction);
    let encoded: cow_solana_rpc::EncodedConfirmedTransactionWithStatusMeta =
        serde_json::from_value(rpc_transaction_json(&tx, 43)).unwrap();
    let info = super::backfill::convert(encoded, signature(6)).expect("convertible");
    let decoder = pure_decoder(settlement, solflow);
    let events = decoder
        .decode(info, Slot(43), signature(6))
        .expect("clean decode");
    assert_eq!(
        events,
        vec![DecodedEvent::Settlement(SettlementEvent::OrderCreated(
            Box::new(expected)
        ))]
    );
}

/// The converter maps the V0 shape too: an ALT-loaded settlement program
/// reached only through a CPI decodes to the same event as the streamed
/// form.
#[tokio::test]
async fn backfilled_v0_cpi_decodes_like_the_streamed_one() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (instruction, expected) = create_order_parts();
    let (payer, router) = (pubkey(9), pubkey(8));

    let mut static_keys = vec![payer, router];
    static_keys.extend(instruction.accounts.iter().map(|meta| meta.pubkey));
    let settlement_index = u8::try_from(static_keys.len()).unwrap();
    let account_indices: Vec<u8> = (2..settlement_index).collect();

    let streamed = tx_info(
        static_keys.clone(),
        vec![],
        vec![settlement],
        vec![CompiledInstruction {
            program_id_index: 1,
            accounts: vec![],
            data: vec![0],
        }],
        vec![InnerInstructions {
            index: 0,
            instructions: vec![inner(
                u32::from(settlement_index),
                account_indices.clone(),
                instruction.data.clone(),
                Some(2),
            )],
        }],
    );

    let message = solana_sdk::message::VersionedMessage::V0(solana_sdk::message::v0::Message {
        header: solana_sdk::message::MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 0,
        },
        account_keys: static_keys,
        recent_blockhash: solana_sdk::hash::Hash::default(),
        instructions: vec![
            solana_sdk::message::compiled_instruction::CompiledInstruction {
                program_id_index: 1,
                accounts: vec![],
                data: vec![0],
            },
        ],
        address_table_lookups: vec![solana_sdk::message::v0::MessageAddressTableLookup {
            account_key: pubkey(7),
            writable_indexes: vec![],
            readonly_indexes: vec![0],
        }],
    });
    let tx = solana_sdk::transaction::VersionedTransaction {
        signatures: vec![signature(6)],
        message,
    };
    let bytes = wincode::serialize(&tx).unwrap();
    let json = serde_json::json!({
        "slot": 43u64,
        "transaction": [base64::prelude::BASE64_STANDARD.encode(bytes), "base64"],
        "meta": {
            "err": null,
            "status": { "Ok": null },
            "fee": 0u64,
            "preBalances": [],
            "postBalances": [],
            "innerInstructions": [{
                "index": 0,
                "instructions": [{
                    "programIdIndex": settlement_index,
                    "accounts": account_indices,
                    "data": solana_sdk::bs58::encode(&instruction.data).into_string(),
                    "stackHeight": 2
                }]
            }],
            "logMessages": [],
            "preTokenBalances": [],
            "postTokenBalances": [],
            "rewards": [],
            "loadedAddresses": {
                "writable": [],
                "readonly": [settlement.to_string()]
            }
        },
        "blockTime": null
    });
    let encoded: cow_solana_rpc::EncodedConfirmedTransactionWithStatusMeta =
        serde_json::from_value(json).unwrap();
    let backfilled = super::backfill::convert(encoded, signature(6)).expect("convertible");

    let decoder = pure_decoder(settlement, solflow);
    let expected = vec![DecodedEvent::Settlement(SettlementEvent::OrderCreated(
        Box::new(expected),
    ))];
    assert_eq!(
        decoder
            .decode(streamed, Slot(43), signature(6))
            .expect("streamed decode"),
        expected
    );
    assert_eq!(
        decoder
            .decode(backfilled, Slot(43), signature(6))
            .expect("backfilled decode"),
        expected
    );
}

/// A decoder over a lazy pool that never connects: `decode` is pure, tests
/// of it stay database-free.
fn pure_decoder(settlement: Pubkey, solflow: Pubkey) -> Decoder {
    let pool = sqlx::PgPool::connect_lazy("postgresql://").unwrap();
    let (_sender, rx) = tokio::sync::mpsc::channel(1);
    Decoder::new(
        Postgres::new(pool),
        SolanaRPC::new_mock_with_mocks(Default::default()),
        rx,
        settlement,
        Some(solflow),
    )
}

/// The finalization audit asks for two signatures (the dead letter and the
/// healthy create), both still known to the chain.
fn mock_rpc_with_signature_statuses() -> SolanaRPC {
    let status = serde_json::json!({
        "slot": 43u64,
        "confirmations": null,
        "err": null,
        "status": { "Ok": null },
        "confirmationStatus": "finalized",
    });
    let statuses = serde_json::json!({
        "context": { "slot": 43u64, "apiVersion": "2.0.0" },
        "value": [status.clone(), status],
    });
    SolanaRPC::new_mock_with_mocks(Mocks::from([(RpcRequest::GetSignatureStatuses, statuses)]))
}

/// `decode` wraps settlement events as `DecodedEvent::Settlement` for `run`
/// to persist, and gates on the transaction meta: a set `meta.err` means a
/// revert that rolled back every account write, so nothing is emitted and
/// nothing is dead-lettered, while an absent meta carries no success flag at
/// all, so nothing is emitted and the transaction is dead-lettered. One
/// fixture throughout, the meta is the only difference.
#[tokio::test]
async fn decode_wraps_events_and_gates_on_transaction_meta() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (mut tx, expected) = create_order_tx();
    let decoder = pure_decoder(settlement, solflow);

    let events = decoder
        .decode(tx.clone(), Slot(5), signature(6))
        .expect("clean decode");
    assert_eq!(
        events,
        vec![DecodedEvent::Settlement(SettlementEvent::OrderCreated(
            Box::new(expected.clone())
        ))]
    );

    tx.meta.as_mut().unwrap().err = Some(TransactionError { err: vec![1] });
    let events = decoder
        .decode(tx.clone(), Slot(5), signature(6))
        .expect("a revert is not a decode failure");
    assert_eq!(events, vec![]);

    tx.meta = None;
    let result = decoder.decode(tx.clone(), Slot(5), signature(6));
    assert_eq!(result, Err(DecodeFailed));
}

/// A settlement instruction with an unknown discriminator fails the whole
/// transaction, the cleanly decoding instruction next to it does not rescue
/// it.
#[test]
fn unknown_discriminator_fails_the_whole_transaction() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (mut tx, _) = create_order_tx();
    // Prepend a settlement instruction whose discriminator byte matches no
    // known instruction.
    let message = tx.transaction.as_mut().unwrap().message.as_mut().unwrap();
    let settlement_index = message
        .account_keys
        .iter()
        .position(|key| key.as_slice() == settlement.to_bytes())
        .unwrap();
    message.instructions.insert(
        0,
        CompiledInstruction {
            program_id_index: u32::try_from(settlement_index).unwrap(),
            accounts: vec![1],
            data: vec![0xFF],
        },
    );

    let ctx = TxContext {
        slot: Slot(5),
        signature: signature(6),
        account_keys: build_account_keys(&tx),
        post_token_balances: vec![],
    };
    let instructions = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(decode_settlement(&instructions, &ctx), Err(DecodeFailed));
}

/// `WithdrawNativeSol` decodes to no event, so the order creation next to it
/// still lands.
#[test]
fn withdraw_native_sol_decodes_to_no_event() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (create, created) = create_order_parts();
    let withdraw: solana_sdk::instruction::Instruction =
        cow_settlement_client::instruction::WithdrawNativeSol {
            program_id: settlement,
            authority: pubkey(13),
            recipient: pubkey(14),
            amount: 1_000,
        }
        .into();
    let tx = tx_from_instructions(pubkey(9), &[withdraw, create]);
    let ctx = TxContext {
        slot: Slot(5),
        signature: signature(6),
        account_keys: build_account_keys(&tx),
        post_token_balances: vec![],
    };
    let instructions = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(
        decode_settlement(&instructions, &ctx),
        Ok(vec![SettlementEvent::OrderCreated(Box::new(created))])
    );
}

/// A `BeginSettle` whose named `FinalizeSettle` is not present in the
/// transaction emits no event and sets the failure flag.
#[test]
fn unpaired_begin_settle_sets_failure_flag() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    // Account list: [solver(0), settlement(1), sysvar(2), state(3), token(4)].
    let account_keys = vec![pubkey(10), settlement, pubkey(22), pubkey(23), pubkey(24)];

    // BeginSettle body with zero orders, naming finalize index 1 while the tx
    // has no instruction 1.
    let mut begin_data = vec![SettlementInstruction::BeginSettle.discriminator()];
    begin_data.extend_from_slice(&1u16.to_le_bytes());
    begin_data.extend_from_slice(&4242i64.to_le_bytes());
    begin_data.push(0);

    let tx = tx_info(
        account_keys,
        vec![],
        vec![],
        vec![CompiledInstruction {
            program_id_index: 1,
            accounts: vec![2, 3, 4],
            data: begin_data,
        }],
        vec![],
    );

    let ctx = TxContext {
        slot: Slot(5),
        signature: signature(6),
        account_keys: build_account_keys(&tx),
        post_token_balances: vec![],
    };
    let instructions = relevant_instructions(&tx, &settlement, Some(&solflow));
    assert_eq!(decode_settlement(&instructions, &ctx), Err(DecodeFailed));
}

/// A `BeginSettle` + `FinalizeSettle` pair built by the client crate decodes
/// to one `SettlementFinalized`, where:
///
/// - the auction id comes from the `BeginSettle` instruction data,
/// - the order's sell amount is the sum of its pulls (300 + 700, both taken
///   from the same order's sell account),
/// - the buy-side amount comes from the `FinalizeSettle` entry paired to its
///   order by position (order `i` is paid by entry `i`),
/// - the trade names the canonical order PDA the builder derives,
/// - the solver is the signer `BeginSettle` names, not the fee payer.
#[test]
fn begin_and_finalize_settle_decode_to_settlement_finalized() {
    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let solver = pubkey(10);
    let fee_payer = pubkey(9);
    let intent = OrderIntent {
        owner: InterfacePubkey::new_from_array([0x11; 32]),
        sell: TokenAsset {
            mint: InterfacePubkey::new_from_array([0x66; 32]),
            token_account: InterfacePubkey::new_from_array([0x33; 32]),
        },
        buy: Asset::TokenProgram(TokenAsset {
            mint: InterfacePubkey::new_from_array([0x55; 32]),
            token_account: InterfacePubkey::new_from_array([0x22; 32]),
        }),
        sell_amount: NonZeroU64::new(1_000).unwrap(),
        buy_amount: NonZeroU64::new(1_234).unwrap(),
        valid_to: 42,
        flags: Flags {
            kind: IntentOrderKind::Sell,
            partially_fillable: false,
        },
        app_data: [0x44; 32],
    };
    let order_pda = find_order_pda(&settlement, &intent.uid()).0;

    let begin = cow_settlement_client::instruction::BeginSettle {
        only_token_program: None,
        program_id: settlement,
        solver,
        finalize_ix_index: 1,
        auction_id: 4242,
        orders: &[cow_settlement_client::instruction::InitializedIntent {
            intent: &intent,
            pulls: &[
                cow_settlement_client::instruction::Pull {
                    destination: pubkey(27),
                    amount: 300,
                },
                cow_settlement_client::instruction::Pull {
                    destination: pubkey(28),
                    amount: 700,
                },
            ],
            use_transfer_checked: false,
        }],
    }
    .into();
    let finalize = cow_settlement_client::instruction::FinalizeSettle {
        only_token_program: None,
        program_id: settlement,
        begin_ix_index: 0,
        orders: &[cow_settlement_client::instruction::FinalizedIntent {
            intent: &intent,
            amount: 1_234,
            use_transfer_checked: false,
        }],
    }
    .into();
    let tx = tx_from_instructions(fee_payer, &[begin, finalize]);

    let ctx = TxContext {
        slot: Slot(5),
        signature: signature(6),
        account_keys: build_account_keys(&tx),
        post_token_balances: vec![],
    };
    let instructions = relevant_instructions(&tx, &settlement, Some(&solflow));
    let events = decode_settlement(&instructions, &ctx).expect("clean decode");

    assert_eq!(
        events,
        vec![SettlementEvent::SettlementFinalized(FinalizedSettlement {
            auction_id: 4242,
            solver,
            tx_signature: signature(6),
            slot: Slot(5),
            instruction_index: 0,
            trades: vec![TradeDelta {
                order_pda,
                amount_withdrawn_delta: 1_000,
                amount_received_delta: 1_234,
            }],
        })]
    );
}

/// Both components as one pipeline: proto `SubscribeUpdate`s go into the
/// ingester and come out of the decoder as persistence writes. This is the
/// only test spanning the channel, so it pins that what the ingester forwards
/// is what the decoder can consume, and it drives all three persistence
/// writes: the bare slot advance for a slot with no events, the dead letter for
/// a failed decode (which suppresses that transaction's events entirely),
/// and the flush driven by a slot status moving past the hold-back window.
#[tokio::test]
#[ignore = "needs the solana.* schema applied locally, run with --test-threads 1"]
async fn solana_db_ingester_to_decoder_persists_decoded_events() {
    let pool = crate::test_db::pool().await;
    crate::test_db::wipe(&pool).await;

    let (settlement, solflow) = (pubkey(1), pubkey(2));
    let (info, expected) = create_order_tx();

    // Slot 42: a reverted transaction, so the slot decodes to no events.
    // The ingester drops transactions without a well-formed signature.
    let mut reverted = info.clone();
    reverted.signature = signature(9).as_ref().to_vec();
    reverted.meta.as_mut().unwrap().err = Some(TransactionError { err: vec![1] });

    // Slot 43, first transaction: a good `CreateOrder` plus an unknown
    // discriminator, so the whole transaction is dead-lettered and none of
    // its events persist.
    let mut partial = info.clone();
    partial.signature = signature(10).as_ref().to_vec();
    let message = partial
        .transaction
        .as_mut()
        .unwrap()
        .message
        .as_mut()
        .unwrap();
    let settlement_index = message
        .account_keys
        .iter()
        .position(|key| key.as_slice() == settlement.to_bytes())
        .unwrap();
    message.instructions.insert(
        0,
        CompiledInstruction {
            program_id_index: u32::try_from(settlement_index).unwrap(),
            accounts: vec![1],
            data: vec![0xFF],
        },
    );

    // Slot 43, second transaction: a clean `CreateOrder`, its event persists
    // with the slot even though its sibling transaction failed.
    let mut healthy = info;
    healthy.signature = signature(11).as_ref().to_vec();

    let (geyser_tx, ingester_task, decoder_task) = spawn_pipeline(
        &pool,
        mock_rpc_with_signature_statuses(),
        settlement,
        Some(solflow),
    );

    for update in [
        Ok(tx_update(42, reverted)),
        Ok(tx_update(43, partial)),
        Ok(tx_update(43, healthy)),
    ] {
        geyser_tx.send(update).await.unwrap();
    }
    // No confirmed status arrived yet, so nothing may flush: the buffers
    // wait and the watermark stays unset.
    let reader = Postgres::new(pool.clone());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(reader.last_indexed_slot().await.unwrap(), None);
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.order_pda")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(events, 0);

    // The confirmed 45 status flushes both buffered slots and advances the
    // watermark to 45. The finalized status advances the finalized
    // watermark, and the quiet confirmed 50 moves the last indexed slot to
    // 50 with nothing to flush. Closing the channel ends the ingester (a
    // terminal stream end) and the decoder drains cleanly behind it, so
    // joining both tasks is the guarantee that every write below has landed.
    for update in [
        slot_status_update(45, SlotStatus::SlotConfirmed),
        slot_status_update(43, SlotStatus::SlotFinalized),
        slot_status_update(50, SlotStatus::SlotConfirmed),
    ] {
        geyser_tx.send(Ok(update)).await.unwrap();
    }
    drop(geyser_tx);
    assert!(ingester_task.await.unwrap().is_err());
    assert!(decoder_task.await.unwrap().is_ok());

    assert_eq!(reader.last_indexed_slot().await.unwrap(), Some(Slot(50)));
    let finalized: i64 = sqlx::query_scalar("SELECT finalized_slot FROM solana.indexer_state")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(finalized, 43);

    // Slot 42 held only the reverted transaction: no dead letter, no rows.
    // The slot-43 transaction with the unknown discriminator is dead-lettered
    // whole, while its clean sibling's `CreateOrder` persists.
    let dead: Vec<(Vec<u8>, i64)> =
        sqlx::query_as("SELECT tx_signature, slot FROM solana.dead_letter")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(dead, vec![(signature(10).as_ref().to_vec(), 43)]);
    let pda: Vec<(Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT order_uid, created_by FROM solana.order_pda")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        pda,
        vec![(
            expected.order_uid.0.to_vec(),
            expected.created_by.to_bytes().to_vec()
        )]
    );
    let (sell_token, buy_token): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT sell_token, buy_token FROM solana.orders WHERE uid = $1")
            .bind(expected.order_uid.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sell_token, expected.sell_mint.to_bytes().to_vec());
    assert_eq!(buy_token, expected.buy_mint.to_bytes().to_vec());
}

/// Backfill end to end: the watermark trails the tip past the replay window,
/// RPC history supplies the missing transaction, and the watermark lands
/// the signature index allowance below the scanned tip with the recovered
/// order persisted.
#[tokio::test]
#[ignore = "needs the solana.* schema applied locally, run with --test-threads 1"]
async fn solana_db_backfill_recovers_the_gap() {
    let pool = crate::test_db::pool().await;
    crate::test_db::wipe(&pool).await;
    let persistence = Postgres::new(pool.clone());
    persistence.write_last_indexed_slot(Slot(40)).await.unwrap();

    let settlement = pubkey(1);
    let (instruction, expected) = create_order_parts();
    let tx = versioned_tx(instruction);
    let mut mocks = Mocks::default();
    mocks.insert(RpcRequest::GetSlot, serde_json::json!(100u64));
    mocks.insert(
        RpcRequest::GetSignaturesForAddress,
        serde_json::json!([{
            "signature": signature(6).to_string(),
            "slot": 43u64,
            "err": null,
            "memo": null,
            "blockTime": null,
            "confirmationStatus": "finalized"
        }]),
    );
    mocks.insert(RpcRequest::GetTransaction, rpc_transaction_json(&tx, 43));

    // A decoder without a stream.
    let (_closed, rx) = tokio::sync::mpsc::channel(1);
    let backfiller = Decoder::new(
        Postgres::new(pool.clone()),
        SolanaRPC::new_mock_with_mocks(mocks),
        rx,
        settlement,
        None,
    );
    backfiller.backfill().await;

    assert_eq!(
        persistence.last_indexed_slot().await.unwrap(),
        Some(Slot(100 - super::backfill::SIGNATURE_INDEX_LAG))
    );
    let (uid, created_by_tx, created_in_slot): (Vec<u8>, Vec<u8>, i64) = sqlx::query_as(
        "SELECT o.uid, p.created_by_tx, p.created_in_slot
         FROM solana.orders o JOIN solana.order_pda p ON p.order_uid = o.uid",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(uid, expected.order_uid.0.to_vec());
    assert_eq!(created_by_tx, signature(6).as_ref().to_vec());
    assert_eq!(created_in_slot, 43);
}

/// The sample order's creation and its settlement in one transaction, so the
/// trade finds its order, compiled as v0 and as v1.
fn create_and_settle_txs() -> [solana_sdk::transaction::VersionedTransaction; 2] {
    use solana_sdk::message::{VersionedMessage, v0, v1};
    let intent = sample_intent();
    let (create, _) = create_order_parts();
    let begin = cow_settlement_client::instruction::BeginSettle {
        only_token_program: None,
        program_id: pubkey(1),
        solver: pubkey(10),
        finalize_ix_index: 2,
        auction_id: 4242,
        orders: &[cow_settlement_client::instruction::InitializedIntent {
            intent: &intent,
            pulls: &[cow_settlement_client::instruction::Pull {
                destination: pubkey(27),
                amount: 1_000,
            }],
            use_transfer_checked: false,
        }],
    }
    .into();
    let finalize = cow_settlement_client::instruction::FinalizeSettle {
        only_token_program: None,
        program_id: pubkey(1),
        begin_ix_index: 1,
        orders: &[cow_settlement_client::instruction::FinalizedIntent {
            intent: &intent,
            amount: 2_000,
            use_transfer_checked: false,
        }],
    }
    .into();
    let instructions = [create, begin, finalize];
    let blockhash = solana_sdk::hash::Hash::default();
    [
        VersionedMessage::V0(
            v0::Message::try_compile(&pubkey(9), &instructions, &[], blockhash).unwrap(),
        ),
        VersionedMessage::V1(
            v1::Message::try_compile_with_config(
                &pubkey(9),
                &instructions,
                blockhash,
                v1::TransactionConfig::empty(),
            )
            .unwrap(),
        ),
    ]
    .map(|message| solana_sdk::transaction::VersionedTransaction {
        signatures: vec![signature(6); usize::from(message.header().num_required_signatures)],
        message,
    })
}

/// The rows [`create_and_settle_txs`] leaves once indexed at slot 43.
async fn assert_create_and_settle_persisted(
    pool: &sqlx::PgPool,
    tx: &solana_sdk::transaction::VersionedTransaction,
) {
    type SettlementRow = (i64, Vec<u8>, i32, Vec<u8>, i64);
    let version = tx.version();
    let settlements: Vec<SettlementRow> = sqlx::query_as(
        "SELECT slot, tx_signature, instruction_index, solver, auction_id FROM solana.settlements",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        settlements,
        vec![(
            43,
            signature(6).as_ref().to_vec(),
            1,
            pubkey(10).to_bytes().to_vec(),
            4242
        )],
        "{version:?}"
    );
    let trades: Vec<(Vec<u8>, i64, i64, i64)> = sqlx::query_as(
        "SELECT order_uid, sell_amount::bigint, buy_amount::bigint, slot FROM solana.trades",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        trades,
        vec![(sample_intent().uid().to_bytes().to_vec(), 1_000, 2_000, 43)],
        "{version:?}"
    );
    let dead: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.dead_letter")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(dead, 0, "{version:?}");
}

/// A settlement fetched over RPC is indexed alike as v0 and as v1.
#[tokio::test]
#[ignore = "needs the solana.* schema applied locally, run with --test-threads 1"]
async fn solana_db_backfill_persists_v0_and_v1_settlements() {
    let pool = crate::test_db::pool().await;
    for tx in create_and_settle_txs() {
        crate::test_db::wipe(&pool).await;
        Postgres::new(pool.clone())
            .write_last_indexed_slot(Slot(40))
            .await
            .unwrap();
        let mut mocks = Mocks::default();
        mocks.insert(RpcRequest::GetSlot, serde_json::json!(100u64));
        mocks.insert(
            RpcRequest::GetSignaturesForAddress,
            serde_json::json!([{
                "signature": signature(6).to_string(),
                "slot": 43u64,
                "err": null,
                "memo": null,
                "blockTime": null,
                "confirmationStatus": "finalized"
            }]),
        );
        mocks.insert(RpcRequest::GetTransaction, rpc_transaction_json(&tx, 43));

        replayer(&pool, mocks).backfill().await;

        assert_create_and_settle_persisted(&pool, &tx).await;
    }
}

/// A streamed settlement is indexed alike as v0 and as v1. The v1 stream
/// message carries the compute budget config v0 has no field for.
#[tokio::test]
#[ignore = "needs the solana.* schema applied locally, run with --test-threads 1"]
async fn solana_db_stream_persists_v0_and_v1_settlements() {
    use yellowstone_grpc_proto::solana::storage::confirmed_block::TransactionConfig;
    let pool = crate::test_db::pool().await;
    for tx in create_and_settle_txs() {
        crate::test_db::wipe(&pool).await;
        let encoded = serde_json::from_value(rpc_transaction_json(&tx, 43)).unwrap();
        let mut info = super::backfill::convert(encoded, signature(6)).expect("convertible");
        if let solana_sdk::message::VersionedMessage::V1(message) = &tx.message {
            let config = message.config;
            info.transaction
                .as_mut()
                .unwrap()
                .message
                .as_mut()
                .unwrap()
                .config = Some(TransactionConfig {
                priority_fee: config.priority_fee,
                compute_unit_limit: config.compute_unit_limit,
                loaded_accounts_data_size_limit: config.loaded_accounts_data_size_limit,
                heap_size: config.heap_size,
            });
        }

        let (geyser_tx, ingester_task, decoder_task) = spawn_pipeline(
            &pool,
            SolanaRPC::new_mock_with_mocks(Mocks::default()),
            pubkey(1),
            None,
        );
        for update in [
            tx_update(43, info),
            slot_status_update(43, SlotStatus::SlotConfirmed),
        ] {
            geyser_tx.send(Ok(update)).await.unwrap();
        }
        drop(geyser_tx);
        assert!(ingester_task.await.unwrap().is_err());
        assert!(decoder_task.await.unwrap().is_ok());

        assert_create_and_settle_persisted(&pool, &tx).await;
    }
}

/// A decoder without a stream over the given mocks.
fn replayer(pool: &sqlx::PgPool, mocks: Mocks) -> Decoder {
    let (_closed, rx) = tokio::sync::mpsc::channel(1);
    Decoder::new(
        Postgres::new(pool.clone()),
        SolanaRPC::new_mock_with_mocks(mocks),
        rx,
        pubkey(1),
        None,
    )
}

/// A healed dead letter: the transaction re-fetches into an order, the row
/// unparks, and the watermark stays put.
#[tokio::test]
#[ignore = "needs the solana.* schema applied locally, run with --test-threads 1"]
async fn solana_db_replay_heals_a_dead_letter() {
    let pool = crate::test_db::pool().await;
    crate::test_db::wipe(&pool).await;
    let persistence = Postgres::new(pool.clone());
    persistence
        .write_last_indexed_slot(Slot(100))
        .await
        .unwrap();
    persistence
        .record_decode_failure(signature(6), Slot(43))
        .await
        .unwrap();

    let (instruction, expected) = create_order_parts();
    let mocks = Mocks::from([(
        RpcRequest::GetTransaction,
        rpc_transaction_json(&versioned_tx(instruction), 43),
    )]);
    replayer(&pool, mocks).replay().await.unwrap();

    let uid: Vec<u8> = sqlx::query_scalar("SELECT uid FROM solana.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(uid, expected.order_uid.0.to_vec());
    let parked: i64 = sqlx::query_scalar("SELECT count(*) FROM solana.dead_letter")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parked, 0);
    assert_eq!(
        persistence.last_indexed_slot().await.unwrap(),
        Some(Slot(100))
    );
}

/// A dead letter that fails again stays parked: an undecodable payload
/// leaves the row untouched.
#[tokio::test]
#[ignore = "needs the solana.* schema applied locally, run with --test-threads 1"]
async fn solana_db_replay_keeps_failing_dead_letters_parked() {
    let pool = crate::test_db::pool().await;
    crate::test_db::wipe(&pool).await;
    let persistence = Postgres::new(pool.clone());
    persistence
        .record_decode_failure(signature(6), Slot(43))
        .await
        .unwrap();

    // An envelope whose payload is not a transaction.
    let garbage = Mocks::from([(
        RpcRequest::GetTransaction,
        serde_json::json!({
            "slot": 43u64,
            "transaction": ["aGVsbG8=", "base64"],
            "meta": { "err": null, "status": { "Ok": null }, "fee": 0u64,
                      "preBalances": [], "postBalances": [], "innerInstructions": [],
                      "logMessages": [], "preTokenBalances": [], "postTokenBalances": [],
                      "rewards": [] },
            "blockTime": null
        }),
    )]);
    replayer(&pool, garbage).replay().await.unwrap();
    let reason: String = sqlx::query_scalar("SELECT reason FROM solana.dead_letter")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reason, "decoder_error");
}
