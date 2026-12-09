//! The sponsored order placement endpoint: a partially signed creation
//! transaction comes in, and every order field derives from it, so the
//! stored order and the transaction creating it on chain cannot disagree.
//!
//! The funder countersigns as fee payer, so only the whitelisted
//! preparation steps may precede the mandatory trailing `CreateOrder`: wrap
//! SOL and delegate the sell account. The bundle must not create the buy
//! token account, placement looks it up instead: the settlement creates a
//! missing one only at the associated token address of the owner, or of
//! the `receiver` the placement names. A native SOL buy has no buy token
//! account: its payout goes to the wallet and creates it when missing, so
//! placement looks the wallet up instead.

use {
    super::{
        mint::{ensure_settleable, is_token_program, token_mints},
        quote::{self, dto},
    },
    crate::infra::{
        api::{Sponsoring, State, ValidationParameters, error},
        db,
    },
    app_data::{AppDataHash, OrderCreationAppData},
    axum::{Json, http::StatusCode},
    bigdecimal::{BigDecimal, ToPrimitive},
    cow_settlement_interface::{
        SettlementError,
        data::intent::{
            Asset,
            ENCODED_NATIVE_SOL_TRANSFER,
            OrderIntent,
            OrderKind as IntentOrderKind,
            hash_bytes,
        },
        instruction::{InstructionInputParsing, create_order::CreateOrderInput},
        pda::{order::find_order_pda, state::find_state_pda},
    },
    cow_solana_rpc::SolanaRPC,
    database::{byte_array::ByteArray, solana::OrderKind},
    serde::Deserialize,
    serde_with::{DisplayFromStr, base64::Base64, serde_as},
    solana_sdk::{
        clock::MAX_PROCESSING_AGE,
        hash::Hash,
        message::{VersionedMessage, compiled_instruction::CompiledInstruction},
        pubkey::Pubkey,
        transaction::VersionedTransaction,
    },
    solana_system_interface::instruction::SystemInstruction,
    solana_token::{
        allowance,
        holds_only_lamports,
        payout_wallet,
        receivable_or_creatable,
        sellable_token_account,
    },
    spl_associated_token_account_interface::address::get_associated_token_address_with_program_id,
    spl_token_interface::instruction::TokenInstruction,
    std::{
        num::NonZero,
        time::{Duration, Instant},
    },
};

mod on_chain;

pub use on_chain::quote_on_chain_orders;

/// Request body: the user's partially signed creation transaction,
/// base64-encoded on the wire. Signed by the owner, with the configured
/// funder as its unsigned fee payer.
#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Params {
    #[serde_as(as = "Base64")]
    // TODO: the alias is deprecated and should be dropped in the future
    #[serde(alias = "transaction")]
    pub partially_signed_tx: Vec<u8>,
    /// The wallet the buy token account belongs to, when that is not the
    /// owner: the wallet `buyTokenAccount` is the associated token account
    /// of, or the wallet itself for a native SOL buy. The settlement creates
    /// a missing account at that address for this wallet. Naming the owner
    /// is the same as leaving it out.
    #[serde(default)]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub receiver: Option<Pubkey>,
    /// The id the quote endpoint answered for this order, if any.
    #[serde(default)]
    pub quote_id: Option<i64>,
    /// The order's app data: the document the intent's `app_data` is the
    /// keccak256 hash of, stored with the order, or that hash once the
    /// document is registered.
    #[serde(default)]
    pub app_data: Option<String>,
    /// The hash the client computed for the `appData` document.
    #[serde(default)]
    pub app_data_hash: Option<AppDataHash>,
}

/// Rejections of a sponsored order placement. The names follow the EVM
/// orderbook's where an equivalent exists, so clients can reuse their
/// handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlacementError {
    SponsoringDisabled,
    InvalidTransaction(&'static str),
    WrongFeePayer,
    WrongRentPayer,
    WrongOrderPda,
    WrongDelegate,
    SameBuyAndSellToken,
    ZeroAmount,
    InvalidNativeBuy(&'static str),
    InvalidSellTokenAccount,
    InsufficientAllowance,
    InsufficientBalance,
    InvalidBuyTokenAccount,
    InsufficientValidTo,
    ExcessiveValidTo,
    InvalidSignature,
    BlockhashExpired,
    DuplicatedOrder,
}

impl From<PlacementError> for error::Reply {
    fn from(error: PlacementError) -> Self {
        let (error_type, description) = match error {
            PlacementError::SponsoringDisabled => (
                "SponsoringDisabled",
                "sponsored order placement is not enabled on this deployment",
            ),
            PlacementError::InvalidTransaction(description) => ("InvalidTransaction", description),
            PlacementError::WrongFeePayer => (
                "WrongFeePayer",
                "the fee payer must be the configured funder account",
            ),
            PlacementError::WrongRentPayer => (
                "WrongRentPayer",
                "the rent payer must be the configured funder account",
            ),
            PlacementError::WrongOrderPda => {
                ("WrongOrderPda", "the order PDA does not match the intent")
            }
            PlacementError::WrongDelegate => (
                "WrongDelegate",
                "the delegation must target the settlement state PDA",
            ),
            PlacementError::SameBuyAndSellToken => {
                ("SameBuyAndSellToken", "buy and sell token must differ")
            }
            PlacementError::ZeroAmount => ("ZeroAmount", "order amounts must not be zero"),
            PlacementError::InvalidNativeBuy(description) => ("InvalidNativeBuy", description),
            PlacementError::InvalidSellTokenAccount => (
                "InvalidSellTokenAccount",
                "the sell token account must be the owner's unfrozen account of the sell mint, \
                 existing or, for a native SOL sell, created by the bundle",
            ),
            PlacementError::InsufficientAllowance => (
                "InsufficientAllowance",
                "the sell token account must allow the settlement state PDA the sell amount",
            ),
            PlacementError::InsufficientBalance => (
                "InsufficientBalance",
                "the sell token account must hold the sell amount, counting the SOL the bundle \
                 wraps",
            ),
            PlacementError::InvalidBuyTokenAccount => (
                "InvalidBuyTokenAccount",
                "the receiver is not the wallet the buy token account belongs to",
            ),
            PlacementError::InsufficientValidTo => (
                "InsufficientValidTo",
                "validTo lies closer than the minimum validity",
            ),
            PlacementError::ExcessiveValidTo => (
                "ExcessiveValidTo",
                "validTo lies further than the maximum validity",
            ),
            PlacementError::InvalidSignature => (
                "InvalidSignature",
                "a required signer other than the funder has not signed",
            ),
            PlacementError::BlockhashExpired => (
                "BlockhashExpired",
                "the transaction's blockhash is no longer valid, sign a fresh one",
            ),
            PlacementError::DuplicatedOrder => ("DuplicatedOrder", "an order with this uid exists"),
        };
        error::reply(StatusCode::BAD_REQUEST, error_type, description)
    }
}

/// Why a placement failed: a refusal the client can act on, or an internal
/// error with the step that failed.
#[derive(Debug)]
enum Failure {
    Refused(PlacementError),
    /// A refusal a check shared with quoting already shaped into its reply.
    Replied(error::Reply),
    Internal {
        err: Box<dyn std::fmt::Debug + Send>,
        step: &'static str,
    },
}

impl Failure {
    fn internal(err: impl std::fmt::Debug + Send + 'static, step: &'static str) -> Self {
        Self::Internal {
            err: Box::new(err),
            step,
        }
    }
}

impl From<PlacementError> for Failure {
    fn from(error: PlacementError) -> Self {
        Self::Refused(error)
    }
}

impl From<Failure> for error::Reply {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Refused(error) => error.into(),
            Failure::Replied(reply) => reply,
            Failure::Internal { .. } => {
                error::reply(StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError", "")
            }
        }
    }
}

/// Handle `POST /api/v1/orders`: validate the transaction, derive the order
/// from it, and persist both. Answers the order uid like the EVM orderbook.
pub async fn create_order(
    state: axum::extract::State<State>,
    Json(params): Json<Params>,
) -> Result<(StatusCode, Json<String>), error::Reply> {
    place(state, params).await.map_err(|failure| {
        match &failure {
            Failure::Refused(error) => tracing::debug!(err = ?error, "error creating order"),
            Failure::Replied(reply) => tracing::debug!(err = ?reply, "error creating order"),
            Failure::Internal { err, step } => tracing::error!(?err, step, "error creating order"),
        }
        failure.into()
    })
}

async fn place(
    state: axum::extract::State<State>,
    params: Params,
) -> Result<(StatusCode, Json<String>), Failure> {
    let Some(sponsoring) = state.sponsoring() else {
        return Err(PlacementError::SponsoringDisabled.into());
    };
    let transaction: VersionedTransaction = wincode::deserialize(&params.partially_signed_tx)
        .map_err(|_| {
            PlacementError::InvalidTransaction("the bytes do not decode to a transaction")
        })?;
    let (mut order, preparations) = validate(sponsoring, &transaction, state.validation())?;
    order.presigned_transaction = params.partially_signed_tx;
    // Naming the owner is the same as naming nobody.
    order.receiver = params
        .receiver
        .filter(|receiver| receiver.to_bytes() != order.owner.0)
        .map(|receiver| ByteArray(receiver.to_bytes()));
    let traders = [
        Some(order.owner),
        order.receiver,
        Some(order.buy_token_account),
    ]
    .into_iter()
    .flatten()
    .map(|account| Pubkey::new_from_array(account.0));
    state
        .refuse_banned_users(traders)
        .await
        .map_err(Failure::Replied)?;
    // The intent signed the hash, so whatever the request names must agree
    // with it, and the hash alone needs its document registered already.
    let intent = AppDataHash(order.app_data.0);
    let app_data = OrderCreationAppData::from_fields(params.app_data, params.app_data_hash)
        .map_err(|err| {
            Failure::Replied(error::reply(
                StatusCode::BAD_REQUEST,
                "InvalidRequestBody",
                err.to_string(),
            ))
        })?
        .unwrap_or(OrderCreationAppData::Hash { hash: intent });
    // A hash the intent did not sign fails regardless, so only its own is
    // looked up.
    let stored = match &app_data {
        OrderCreationAppData::Hash { hash } if *hash == intent => {
            super::app_data::find(state.pool(), *hash)
                .await
                .map_err(|err| Failure::internal(err, "find app data"))?
        }
        _ => None,
    };
    let document = super::app_data::resolve(
        &app_data,
        stored.as_deref(),
        Some(intent),
        state.app_data_size_limit(),
    )
    .map_err(|err| Failure::Replied(err.into()))?;
    let payout = check_accounts(sponsoring, &order, &preparations).await?;
    // An existing buy token account can belong to a wallet other than the
    // owner and the receiver, and the autopilot drops the order then.
    state
        .refuse_banned_users([payout])
        .await
        .map_err(Failure::Replied)?;

    // The countersign re-checks freshness, so the stored expiry only has to
    // be an upper bound: the tip cannot have moved past the blockhash's own
    // last valid height by more than the maximum age.
    let blockhash = transaction.message.recent_blockhash();
    let valid = blockhash_valid(&sponsoring.rpc, blockhash, sponsoring.blockhash_catch_up)
        .await
        .map_err(|err| Failure::internal(err, "blockhash validity check"))?;
    if !valid {
        return Err(PlacementError::BlockhashExpired.into());
    }
    let height = sponsoring
        .rpc
        .block_height()
        .await
        .map_err(|err| Failure::internal(err, "block height fetch"))?;
    order.last_valid_block_height = u64::from(height) + MAX_PROCESSING_AGE as u64;

    // Short-circuit replays with a cheap read before the insert. A replayed
    // transaction usually dies at the blockhash check already, and the
    // insert's unique violation stays as the race-safe backstop.
    let duplicate = db::order_exists(state.pool(), &order.uid.0)
        .await
        .map_err(|err| Failure::internal(err, "order existence check"))?;
    if duplicate {
        return Err(PlacementError::DuplicatedOrder.into());
    }

    let quote = find_or_create_quote(
        &state,
        &(&order).into(),
        params.quote_id,
        chrono::Utc::now(),
    )
    .await?;

    let uid = const_hex::encode_prefixed(order.uid.0);
    if let Err(err) =
        db::insert_sponsored_order(state.pool(), &order, quote.as_ref(), &document).await
    {
        let duplicate = err
            .downcast_ref::<sqlx::Error>()
            .and_then(|err| err.as_database_error())
            .is_some_and(|db| db.is_unique_violation());
        if duplicate {
            return Err(PlacementError::DuplicatedOrder.into());
        }
        return Err(Failure::internal(err, "sponsored order insert"));
    }
    let quote_id = quote.as_ref().map(|quote| quote.quote_id);
    let quote_solver = quote
        .as_ref()
        .map(|quote| Pubkey::new_from_array(quote.solver.0));
    let position = MarketPosition::of(
        order.kind,
        order.sell_amount,
        order.buy_amount,
        quote.as_ref(),
    );
    metrics()
        .orders
        .with_label_values(&[position.as_str(), "created"])
        .inc();
    tracing::info!(
        order_uid = %uid,
        ?quote_id,
        ?quote_solver,
        in_market = position == MarketPosition::InMarket,
        "order created"
    );
    Ok((StatusCode::CREATED, Json(uid)))
}

/// How often placement asks the node again about a blockhash it has not
/// confirmed, about one slot.
const BLOCKHASH_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Whether `blockhash` is usable, waiting up to `catch_up` for the node to
/// confirm it. The node reports a blockhash from a slot it has not confirmed
/// yet as invalid, and the client may read one from a node ahead of ours. A
/// blockhash the node does not know even at processed commitment is expired,
/// or newer than anything the node has seen, so it is refused without waiting.
async fn blockhash_valid(
    rpc: &SolanaRPC,
    blockhash: &Hash,
    catch_up: Duration,
) -> Result<bool, cow_solana_rpc::Error> {
    if rpc.is_blockhash_valid(blockhash).await? {
        return Ok(true);
    }
    if catch_up.is_zero() || !rpc.is_blockhash_valid_at_processed(blockhash).await? {
        return Ok(false);
    }
    let deadline = Instant::now() + catch_up;
    loop {
        tokio::time::sleep(BLOCKHASH_POLL_INTERVAL).await;
        if rpc.is_blockhash_valid(blockhash).await? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
    }
}

/// Check the transaction is exactly the sponsored-creation shape and derive
/// the order and its preparations from it. The expiry and transaction bytes
/// are filled by the caller.
fn validate(
    sponsoring: &Sponsoring,
    transaction: &VersionedTransaction,
    validation: ValidationParameters,
) -> Result<(db::SponsoredOrder, Vec<PreparationStep>), PlacementError> {
    let message = &transaction.message;
    // A v1 message carries its priority fee in its config, out of reach of
    // the compute-budget pricing below, and the funder would pay it.
    if matches!(message, VersionedMessage::V1(_)) {
        return Err(PlacementError::InvalidTransaction(
            "a creation transaction must be legacy or v0",
        ));
    }
    if message
        .address_table_lookups()
        .is_some_and(|lookups| !lookups.is_empty())
    {
        return Err(PlacementError::InvalidTransaction(
            "a creation transaction must not use address lookup tables",
        ));
    }
    let keys = message.static_account_keys();
    if keys.first() != Some(&sponsoring.funder) {
        return Err(PlacementError::WrongFeePayer);
    }
    let signers = usize::from(message.header().num_required_signatures);
    // The funder pays the base fee for every required signature, and the
    // header is client-controlled.
    if signers != 2 {
        return Err(PlacementError::InvalidTransaction(
            "a creation transaction must have exactly two required signers: the funder and the \
             owner",
        ));
    }
    if transaction.signatures.len() != signers {
        return Err(PlacementError::InvalidTransaction(
            "a creation transaction must have exactly one signature slot per required signer",
        ));
    }
    transaction
        .sanitize()
        .map_err(|_| PlacementError::InvalidTransaction("the transaction is malformed"))?;
    let unique_keys: std::collections::HashSet<_> = keys.iter().collect();
    if unique_keys.len() != keys.len() {
        return Err(PlacementError::InvalidTransaction(
            "a creation transaction must not contain duplicate account keys",
        ));
    }
    // Wallets wrap the bundle in instructions of their own, before and after
    // ours, so those sit outside the template.
    let mut bundle = Vec::with_capacity(message.instructions().len());
    let mut compute_budget = ComputeBudget::default();
    for instruction in message.instructions() {
        match keys.get(usize::from(instruction.program_id_index)) {
            Some(&solana_compute_budget_interface::ID) => compute_budget.read(&instruction.data)?,
            Some(&LIGHTHOUSE_PROGRAM) => check_lighthouse(&instruction.data)?,
            _ => bundle.push(instruction),
        }
    }
    // The funder is fee payer, so the priority fee the client asked for comes
    // out of its balance.
    let priority_fee = compute_budget.max_priority_fee_lamports();
    if priority_fee > u128::from(sponsoring.max_priority_fee_lamports) {
        tracing::debug!(
            price = ?compute_budget.price,
            limit = ?compute_budget.limit,
            %priority_fee,
            "priority fee above the sponsored ceiling"
        );
        return Err(PlacementError::InvalidTransaction(
            "the priority fee is above the sponsored ceiling",
        ));
    }
    let Some((instruction, preparations)) = bundle.split_last() else {
        return Err(PlacementError::InvalidTransaction(
            "the transaction carries no instructions",
        ));
    };
    if keys.get(usize::from(instruction.program_id_index)) != Some(&sponsoring.settlement_program) {
        return Err(PlacementError::InvalidTransaction(
            "the transaction must end with a CreateOrder instruction",
        ));
    }
    let accounts = resolve_accounts(instruction, keys)?;
    let input = CreateOrderInput::parse(&instruction.data, &accounts)
        .map_err(|_| PlacementError::InvalidTransaction("not a CreateOrder instruction"))?;
    if *input.created_by != sponsoring.funder {
        return Err(PlacementError::WrongRentPayer);
    }
    let intent = OrderIntent::try_from(&input.intent_bytes).map_err(|err| {
        if err == SettlementError::ZeroOrderAmount.into() {
            PlacementError::ZeroAmount
        } else {
            PlacementError::InvalidTransaction("the intent bytes do not decode")
        }
    })?;
    let uid = hash_bytes(&input.intent_bytes);
    // The signature loop below skips the funder's slot, so a funder-owned
    // intent would be authorized by the countersign alone.
    if intent.owner == sponsoring.funder {
        return Err(PlacementError::InvalidTransaction(
            "the funder cannot own a sponsored order",
        ));
    }
    // The program authenticates the instruction's owner account, so that
    // account must match the intent and occupy a required-signer index.
    if *input.owner != intent.owner {
        return Err(PlacementError::InvalidTransaction(
            "the instruction owner must match the order owner",
        ));
    }
    let owner_index = usize::from(instruction.accounts[0]);
    if owner_index >= signers {
        return Err(PlacementError::InvalidSignature);
    }
    // Buying native SOL counts as buying wSOL.
    let buy_mint = match &intent.buy {
        Asset::TokenProgram(buy) => buy.mint,
        Asset::Native(_) => spl_token_interface::native_mint::ID,
    };
    if intent.sell.mint == buy_mint {
        return Err(PlacementError::SameBuyAndSellToken);
    }
    let order_pda = find_order_pda(&sponsoring.settlement_program, &uid).0;
    if *input.order_pda != order_pda {
        return Err(PlacementError::WrongOrderPda);
    }
    let now = chrono::Utc::now().timestamp();
    let bound = |validity: std::time::Duration| {
        now.saturating_add(i64::try_from(validity.as_secs()).unwrap_or(i64::MAX))
    };
    if i64::from(intent.valid_to) < bound(validation.min_validity) {
        return Err(PlacementError::InsufficientValidTo);
    }
    if i64::from(intent.valid_to) > bound(validation.max_validity) {
        return Err(PlacementError::ExcessiveValidTo);
    }

    // The preparation instructions may only follow the template: each step
    // at most once, in template order, every step omittable.
    let state_pda = find_state_pda(&sponsoring.settlement_program).0;
    let mut steps: Vec<PreparationStep> = Vec::new();
    for preparation in preparations {
        let step = preparation_step(&state_pda, &intent, keys, preparation)?;
        if steps.last().is_some_and(|last| step.rank() <= last.rank()) {
            return Err(PlacementError::InvalidTransaction(
                "the instructions do not follow the sponsored template order",
            ));
        }
        steps.push(step);
    }

    // Every required signer except the funder must have signed: the funder's
    // slot stays a placeholder until the autopilot countersigns.
    let message_bytes = message.serialize();
    for (index, key) in keys.iter().take(signers).enumerate() {
        if *key == sponsoring.funder {
            continue;
        }
        let signed = transaction
            .signatures
            .get(index)
            .is_some_and(|signature| signature.verify(key.as_ref(), &message_bytes));
        if !signed {
            return Err(PlacementError::InvalidSignature);
        }
    }

    Ok((build_order(intent, uid, order_pda), steps))
}

/// Reject an order on a mint the settlement program cannot move, a sell token
/// account that is missing without the bundle creating it or is not the
/// owner's unfrozen account of the sell mint, a sell token account allowing
/// the settlement state PDA less than the sell amount without the bundle
/// approving it or holding less than the sell amount once the bundle wraps SOL
/// into it, a preparation step naming a token program that does not own
/// its mint, a native SOL buy paying an account the System Program does not
/// own or leaving its wallet under the rent-exempt minimum, a receiver the buy
/// token account does not belong to, and a token buy whose buy token account
/// the settlement can neither pay out to nor create for the wallet it belongs
/// to. Lamports paid to a program or a sysvar revert the settlement, and a
/// program-owned account strands them. The payout creates a missing wallet.
/// Returns the wallet that gets the payout.
async fn check_accounts(
    sponsoring: &Sponsoring,
    order: &db::SponsoredOrder,
    preparations: &[PreparationStep],
) -> Result<Pubkey, Failure> {
    let [sell, buy, sell_account, buy_account, owner] = [
        order.sell_token,
        order.buy_token,
        order.sell_token_account,
        order.buy_token_account,
        order.owner,
    ]
    .map(|key| Pubkey::new_from_array(key.0));
    let receiver = order
        .receiver
        .map(|receiver| Pubkey::new_from_array(receiver.0));
    let wallet = (buy == ENCODED_NATIVE_SOL_TRANSFER).then_some(buy_account);
    let token_account = wallet.is_none().then_some(buy_account);
    let mints: Vec<Pubkey> = token_mints(sell, buy).collect();
    let lookup = sponsoring.mints.lookup(mints.iter().copied());
    let accounts = sponsoring
        .rpc
        .multiple_accounts(
            lookup
                .unread()
                .chain(wallet)
                .chain(token_account)
                .chain([sell_account]),
        )
        .await
        .map_err(|err| Failure::internal(err, "order account lookup"))?;
    let verdicts = lookup.resolve(&accounts);
    ensure_settleable(&verdicts, mints).map_err(Failure::Replied)?;
    let existing = accounts
        .get(&sell_account)
        .filter(|found| !holds_only_lamports(found));
    let creates = preparations
        .iter()
        .any(|step| matches!(step, PreparationStep::WrapCreate { .. }));
    // The bundle's approve replaces the delegation, for at least the sell
    // amount.
    let approves = preparations
        .iter()
        .any(|step| matches!(step, PreparationStep::Approve { .. }));
    let syncs = preparations
        .iter()
        .any(|step| matches!(step, PreparationStep::WrapSync { .. }));
    let held = match existing {
        Some(found) => {
            let state = sellable_token_account(found, &sell, &owner)
                .ok_or(PlacementError::InvalidSellTokenAccount)?;
            let state_pda = find_state_pda(&sponsoring.settlement_program).0;
            if !approves && allowance(&state, &state_pda) < order.sell_amount {
                return Err(PlacementError::InsufficientAllowance.into());
            }
            state.amount
        }
        None if !creates => return Err(PlacementError::InvalidSellTokenAccount.into()),
        // A created account delegates nothing.
        None if !approves => return Err(PlacementError::InsufficientAllowance.into()),
        None => 0,
    };
    // Wrapped SOL counts only once synced. A lower bound: the sync also counts
    // lamports already in the account.
    let wrapped = preparations
        .iter()
        .find_map(|step| match step {
            PreparationStep::WrapTransfer { lamports } if syncs => Some(*lamports),
            _ => None,
        })
        .unwrap_or(0);
    if held.saturating_add(wrapped) < order.sell_amount {
        return Err(PlacementError::InsufficientBalance.into());
    }
    // The receiver only names whose account the payout lands in: the wallet
    // itself for a native SOL buy, the wallet the buy token account is the
    // associated token account of otherwise.
    if let Some(receiver) = receiver {
        let names_buy_account = match (wallet, verdicts.get(&buy).copied().and_then(Result::ok)) {
            (Some(wallet), _) => receiver == wallet,
            (None, Some(program)) => {
                buy_account
                    == get_associated_token_address_with_program_id(
                        &receiver,
                        &buy,
                        &program.address(),
                    )
            }
            (None, None) => false,
        };
        if !names_buy_account {
            return Err(PlacementError::InvalidBuyTokenAccount.into());
        }
    }
    if let Some(wallet) = wallet
        && accounts
            .get(&wallet)
            .is_some_and(|account| account.owner != solana_system_interface::program::ID)
    {
        return Err(PlacementError::InvalidNativeBuy(
            "a native SOL buy must pay a wallet owned by the System Program",
        )
        .into());
    }
    if let Some(wallet) = wallet
        && !super::receivable_native_payout(
            accounts.get(&wallet),
            order.buy_amount,
            order.partially_fillable,
        )
    {
        return Err(PlacementError::InvalidNativeBuy(
            "a native SOL buy must leave its wallet rent-exempt",
        )
        .into());
    }
    if let Some(account) = token_account
        && !receivable_or_creatable(
            accounts.get(&account),
            &account,
            &buy,
            &receiver.unwrap_or(owner),
            verdicts.get(&buy).copied().and_then(Result::ok),
        )
    {
        return Err(PlacementError::InvalidTransaction(
            "the buy token account cannot receive the payout",
        )
        .into());
    }
    // The parser matched every preparation step to the sell mint.
    let owned = preparations
        .iter()
        .filter_map(PreparationStep::token_program)
        .all(|program| {
            verdicts
                .get(&sell)
                .is_some_and(|verdict| verdict.is_ok_and(|owner| owner.address() == program))
        });
    if !owned {
        return Err(PlacementError::InvalidTransaction(
            "a preparation step names a token program that does not own its mint",
        )
        .into());
    }
    // The autopilot checks the same wallet.
    Ok(payout_wallet(
        accounts.get(&buy_account),
        &buy_account,
        &buy,
        &receiver.unwrap_or(owner),
    ))
}

/// The quote copy to store under the order, the EVM `get_or_create_quote`:
/// the quote `quote_id` names when it matches the order and is unexpired,
/// for an order naming none the best stored quote with its pair, side and
/// fixed amount, else a fresh one from the quote competition, stored. Either
/// way the copy carries the order's own execution cost. A named quote that
/// fails is quoted afresh, not swapped for another stored one, and so is an
/// order whose stored quote cannot be costed. `None` when the fresh quote
/// has no route or no native price, or its costs swallow the order's amount:
/// the EVM orderbook places such an order as out of market. Any other
/// failure of the fresh quote rejects the order with the quote's reply.
///
/// A stored quote counts as unexpired when it was at `seen`, the moment the
/// backend first saw the order. The fresh quote is computed at the current
/// time.
async fn find_or_create_quote(
    state: &State,
    order: &db::UnquotedOrder,
    quote_id: Option<i64>,
    seen: chrono::DateTime<chrono::Utc>,
) -> Result<Option<db::OrderQuote>, Failure> {
    let pool = state.pool();
    let order_uid = const_hex::encode_prefixed(order.uid.0);
    let request = quote_request(order);
    let found = match quote_id {
        Some(id) => link_quote(pool, id, order, seen).await,
        None => {
            let search = db::QuoteSearch {
                sell_token: order.sell_token,
                buy_token: order.buy_token,
                kind: order.kind,
                amount: match order.kind {
                    OrderKind::Sell => order.sell_amount,
                    OrderKind::Buy => order.buy_amount,
                },
            };
            match db::find_quote(pool, &search, seen).await {
                Ok(quote) => quote,
                // A fresh quote stands in, as on the EVM orderbook.
                Err(err) => {
                    tracing::warn!(%order_uid, ?err, "quote search failed, quoting afresh");
                    None
                }
            }
        }
    };
    if let Some(quote) = found {
        let id = quote.id;
        if let Some(quote) = order_quote(state, &request, quote).await? {
            tracing::debug!(quote_id = id, %order_uid, "found quote for order creation");
            return Ok(Some(quote));
        }
        tracing::debug!(quote_id = id, %order_uid, "quote link dropped, the quote cannot be costed");
    }
    let quoted = match quote::compute(state, &request, chrono::Utc::now()).await {
        Ok(quoted) => quoted,
        Err(err @ (quote::Error::NoLiquidity(_) | quote::Error::SellAmountDoesNotCoverFee)) => {
            tracing::debug!(%order_uid, ?err, "placing order without quote");
            return Ok(None);
        }
        Err(err) => return Err(Failure::Replied(err.into())),
    };
    let quote = quoted.row(&request);
    let execution_cost = quoted.execution_cost();
    let id = db::save_quote(pool, &quote)
        .await
        .map_err(|err| Failure::internal(err, "quote insert"))?;
    quoted.log(Some(id));
    tracing::debug!(
        original_quote_id = ?quote_id,
        quote_id = id,
        %order_uid,
        "computed fresh quote for order creation"
    );
    Ok(Some(db::OrderQuote {
        quote_id: id,
        sell_amount: BigDecimal::from(quote.sell_amount),
        buy_amount: BigDecimal::from(quote.buy_amount),
        execution_cost,
        solver: quote.solver,
        verified: quote.verified,
    }))
}

/// The copy of the stored `quote` for the order `request` describes: the
/// route with the cost that order pays on it, its own buy token account's
/// rent on top of the quote's network fee, like the additional cost the EVM
/// `find_quote` adds. The cost converts at the quote's native price of the
/// token the order does not fix. `None` when the quote was stored without
/// that price or the cost does not fit.
async fn order_quote(
    state: &State,
    request: &dto::Request,
    quote: db::StoredQuote,
) -> Result<Option<db::OrderQuote>, Failure> {
    let price = match quote.kind {
        OrderKind::Sell => &quote.buy_token_price,
        OrderKind::Buy => &quote.sell_token_price,
    };
    let (Some(price), Some(network_fee)) = (
        price.to_u64().and_then(NonZero::new),
        quote.network_fee.to_u64(),
    ) else {
        return Ok(None);
    };
    let execution_cost = quote::order_cost(state.sponsoring(), request, network_fee, price)
        .await
        .map_err(Failure::Replied)?;
    Ok(execution_cost.map(|execution_cost| db::OrderQuote {
        quote_id: quote.id,
        sell_amount: quote.sell_amount,
        buy_amount: quote.buy_amount,
        execution_cost,
        solver: quote.solver,
        verified: quote.verified,
    }))
}

/// The request for a fresh quote of `order`: what its owner is quoted now for
/// the amount the order fixes, by every driver, verified like the EVM
/// orderbook's. A sell order sells its amount whole, so that is a
/// `sellAmountBeforeFee`. The buy token account stands as the receiver, so a
/// missing one is priced as created at settlement.
fn quote_request(order: &db::UnquotedOrder) -> dto::Request {
    let key = |bytes: ByteArray<32>| Pubkey::new_from_array(bytes.0);
    dto::Request {
        from: key(order.owner),
        sell_token: key(order.sell_token),
        buy_token: key(order.buy_token),
        receiver: Some(key(order.buy_token_account)),
        side: match order.kind {
            OrderKind::Sell => dto::Side::Sell {
                sell_amount: dto::SellAmount::BeforeFee {
                    value: order.sell_amount,
                },
            },
            OrderKind::Buy => dto::Side::Buy {
                buy_amount_after_fee: order.buy_amount,
            },
        },
        validity: None,
        app_data: OrderCreationAppData::Hash {
            hash: AppDataHash(order.app_data.0),
        },
        price_quality: dto::PriceQuality::Verified,
    }
}

/// The stored quote `id` names when it matches the order (same pair and
/// side, same fixed amount, unexpired at `seen`), `None` otherwise. The
/// unfixed side carries the user's slippage and stays unchecked, like the
/// EVM `find_quote` match, so the linked quote's promised price is not a
/// trustworthy value.
async fn link_quote(
    pool: &sqlx::PgPool,
    id: i64,
    order: &db::UnquotedOrder,
    seen: chrono::DateTime<chrono::Utc>,
) -> Option<db::StoredQuote> {
    let order_uid = const_hex::encode_prefixed(order.uid.0);
    let quote = match db::read_quote(pool, id).await {
        Ok(Some(quote)) => quote,
        Ok(None) => {
            tracing::debug!(id, %order_uid, "quote link dropped, no such quote");
            return None;
        }
        Err(err) => {
            tracing::warn!(id, %order_uid, ?err, "quote link dropped, lookup failed");
            return None;
        }
    };
    // The unfixed side of the order carries the user's slippage, so only the
    // fixed one is expected to equal the quote's.
    let fixed_amount_matches = match order.kind {
        OrderKind::Sell => quote.sell_amount.to_u64() == Some(order.sell_amount),
        OrderKind::Buy => quote.buy_amount.to_u64() == Some(order.buy_amount),
    };
    let sell_token_matches = quote.sell_token == order.sell_token;
    let buy_token_matches = quote.buy_token == order.buy_token;
    let kind_matches = quote.kind == order.kind;
    let unexpired = quote.expiration > seen;
    let matches = sell_token_matches
        && buy_token_matches
        && kind_matches
        && fixed_amount_matches
        && unexpired;
    if !matches {
        tracing::debug!(
            id,
            %order_uid,
            sell_token_matches,
            buy_token_matches,
            kind_matches,
            fixed_amount_matches,
            unexpired,
            "quote link dropped, the quote does not match the order"
        );
        return None;
    }
    Some(quote)
}

/// Whether an order's limit sat within its quote when it was placed, the EVM
/// `is_order_outside_market_price` check. The quote's execution cost comes
/// out of the side the order does not fix: a sell order is compared with the
/// route's buy amount less the cost, a buy order with its sell amount plus
/// the cost. An order without a quote, with a quote amount past `u64`, or
/// with a cost the amount cannot absorb is out of market.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarketPosition {
    InMarket,
    OutOfMarket,
}

impl MarketPosition {
    fn of(
        kind: OrderKind,
        sell_amount: u64,
        buy_amount: u64,
        quote: Option<&db::OrderQuote>,
    ) -> Self {
        let in_market = quote
            .and_then(|quote| {
                db::net_quote(
                    kind,
                    &quote.sell_amount,
                    &quote.buy_amount,
                    quote.execution_cost,
                )
            })
            .is_some_and(|(quote_sell, quote_buy)| {
                u128::from(sell_amount) * u128::from(quote_buy)
                    >= u128::from(quote_sell) * u128::from(buy_amount)
            });
        if in_market {
            Self::InMarket
        } else {
            Self::OutOfMarket
        }
    }

    /// The metric label values keep the EVM `market`/`limit` naming.
    fn as_str(self) -> &'static str {
        match self {
            Self::InMarket => "market",
            Self::OutOfMarket => "limit",
        }
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Orders by market position, `market` or `limit`, and operation. An
    /// order created on chain counts once the orderbook stores its quote
    /// decision.
    #[metric(name = "orderbook_orders", labels("kind", "operation"))]
    orders: prometheus::IntCounterVec,
    /// Quote decisions for orders created on chain, by outcome: `linked`,
    /// `no_quote`, `failed`, `write_failed` or `too_late`.
    #[metric(name = "orderbook_on_chain_order_quotes", labels("outcome"))]
    on_chain_order_quotes: prometheus::IntCounterVec,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
}

/// Create every placement series at zero, so a query over one reads 0
/// instead of no data before its first order.
pub fn initialize_metrics() {
    let metrics = metrics();
    for position in [MarketPosition::InMarket, MarketPosition::OutOfMarket] {
        metrics
            .orders
            .with_label_values(&[position.as_str(), "created"])
            .reset();
    }
    for outcome in on_chain::Outcome::ALL {
        metrics
            .on_chain_order_quotes
            .with_label_values(&[outcome.as_str()])
            .reset();
    }
}

/// Resolve an instruction's account indexes into the transaction's keys.
fn resolve_accounts(
    instruction: &CompiledInstruction,
    keys: &[Pubkey],
) -> Result<Vec<Pubkey>, PlacementError> {
    let accounts: Vec<_> = instruction
        .accounts
        .iter()
        .filter_map(|&index| keys.get(usize::from(index)).copied())
        .collect();
    if accounts.len() != instruction.accounts.len() {
        return Err(PlacementError::InvalidTransaction(
            "an account index is out of range",
        ));
    }
    Ok(accounts)
}

/// A preparation step of the sponsored template.
#[derive(Debug)]
enum PreparationStep {
    /// Creates the owner's wSOL account, idempotently.
    WrapCreate { token_program: Pubkey },
    /// Moves the owner's SOL into the wSOL account.
    WrapTransfer { lamports: u64 },
    /// Syncs the wSOL account's balance with its lamports.
    WrapSync { token_program: Pubkey },
    /// Delegates at least the sell amount to the settlement state PDA.
    Approve { token_program: Pubkey },
}

impl PreparationStep {
    /// Template position. Ascending ranks encode the only accepted
    /// instruction order.
    fn rank(&self) -> u8 {
        match self {
            Self::WrapCreate { .. } => 1,
            Self::WrapTransfer { .. } => 2,
            Self::WrapSync { .. } => 3,
            Self::Approve { .. } => 4,
        }
    }

    fn token_program(&self) -> Option<Pubkey> {
        match self {
            Self::WrapCreate { token_program }
            | Self::WrapSync { token_program }
            | Self::Approve { token_program } => Some(*token_program),
            Self::WrapTransfer { .. } => None,
        }
    }
}

/// The compute units a transaction can consume at most, whatever it declares.
/// A transaction that names no limit is priced against this, since the units
/// the runtime would otherwise grant depend on which programs each
/// instruction calls.
const MAX_COMPUTE_UNIT_LIMIT: u32 = 1_400_000;

/// Lighthouse, the guard program wallets wrap a transaction in to assert the
/// state it leaves behind.
const LIGHTHOUSE_PROGRAM: Pubkey =
    Pubkey::from_str_const("L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95");

/// Lighthouse's assertion instructions, `AssertAccountData` through
/// `AssertBubblegumTreeConfigAccount`. Each reads account state and aborts the
/// transaction on a mismatch, so none of them spends the funder's lamports.
/// The two variants below the range, `MemoryWrite` and `MemoryClose`, name a
/// payer that funds a memory account's rent, and on a sponsored creation that
/// payer can be the funder.
const LIGHTHOUSE_ASSERTIONS: std::ops::RangeInclusive<u8> = 2..=17;

/// Accept only a Lighthouse assertion. The program is upgradeable at a fixed
/// address, so an instruction this build does not know is refused rather than
/// assumed harmless.
fn check_lighthouse(data: &[u8]) -> Result<(), PlacementError> {
    match data.first() {
        Some(discriminator) if LIGHTHOUSE_ASSERTIONS.contains(discriminator) => Ok(()),
        _ => Err(PlacementError::InvalidTransaction(
            "only lighthouse assertions are accepted on a sponsored creation",
        )),
    }
}

/// What the client asked the runtime to charge for priority.
#[derive(Default)]
struct ComputeBudget {
    /// Micro-lamports per compute unit.
    price: Option<u64>,
    /// Compute units the transaction may consume.
    limit: Option<u32>,
}

impl ComputeBudget {
    /// Read one compute-budget instruction. Duplicates of a kind are rejected
    /// because the runtime rejects them too, so accepting one would price the
    /// transaction off a value that never takes effect.
    fn read(&mut self, data: &[u8]) -> Result<(), PlacementError> {
        // Discriminators of `SetComputeUnitLimit` (u32) and
        // `SetComputeUnitPrice` (u64), both little-endian.
        let (slot_taken, malformed) = match data.split_first() {
            Some((2, limit)) => {
                let limit = limit
                    .try_into()
                    .map(u32::from_le_bytes)
                    .map_err(|_| "malformed compute unit limit");
                (self.limit.is_some(), limit.map(|v| self.limit = Some(v)))
            }
            Some((3, price)) => {
                let price = price
                    .try_into()
                    .map(u64::from_le_bytes)
                    .map_err(|_| "malformed compute unit price");
                (self.price.is_some(), price.map(|v| self.price = Some(v)))
            }
            // Heap frames and data size limits cost the funder nothing.
            _ => return Ok(()),
        };
        if slot_taken {
            return Err(PlacementError::InvalidTransaction(
                "the transaction sets a compute budget twice",
            ));
        }
        malformed.map_err(PlacementError::InvalidTransaction)
    }

    /// The most the transaction could pay in priority fee, in lamports,
    /// rounded up. An undeclared limit is priced at the network ceiling.
    fn max_priority_fee_lamports(&self) -> u128 {
        let Some(price) = self.price else {
            return 0;
        };
        let limit = self.limit.unwrap_or(MAX_COMPUTE_UNIT_LIMIT);
        // Micro-lamports per unit times units, rounded up to whole lamports.
        (u128::from(price) * u128::from(limit)).div_ceil(1_000_000)
    }
}

/// Classify one preparation instruction against the sponsored template and
/// pin every account it touches to the order. The funder pays for the whole
/// transaction, so anything the template does not name is rejected.
fn preparation_step(
    state_pda: &Pubkey,
    intent: &OrderIntent,
    keys: &[Pubkey],
    instruction: &CompiledInstruction,
) -> Result<PreparationStep, PlacementError> {
    let Some(program) = keys.get(usize::from(instruction.program_id_index)) else {
        return Err(PlacementError::InvalidTransaction(
            "an account index is out of range",
        ));
    };
    let accounts = resolve_accounts(instruction, keys)?;
    // Wrap steps only make sense when the order sells native SOL through the
    // wSOL mint.
    let wrapped_sell = intent.sell.mint == spl_token_interface::native_mint::ID;

    if *program == solana_system_interface::program::ID {
        let Ok(SystemInstruction::Transfer { lamports }) = bincode::deserialize(&instruction.data)
        else {
            return Err(PlacementError::InvalidTransaction(
                "only a transfer is accepted from the system program",
            ));
        };
        let [from, to] = accounts[..] else {
            return Err(PlacementError::InvalidTransaction(
                "a wrap transfer names a sender and a recipient",
            ));
        };
        if !wrapped_sell {
            return Err(PlacementError::InvalidTransaction(
                "wrap steps apply only to orders selling native SOL",
            ));
        }
        if from != intent.owner {
            return Err(PlacementError::InvalidTransaction(
                "the wrap transfer must come from the order owner",
            ));
        }
        if to != intent.sell.token_account {
            return Err(PlacementError::InvalidTransaction(
                "the wrap transfer must fund the sell token account",
            ));
        }
        Ok(PreparationStep::WrapTransfer { lamports })
    } else if is_token_program(program) {
        let token_program = *program;
        // Token-2022 encodes these instructions the way SPL Token does.
        match TokenInstruction::unpack(&instruction.data) {
            Ok(TokenInstruction::SyncNative) => {
                let [account] = accounts[..] else {
                    return Err(PlacementError::InvalidTransaction(
                        "a sync names one account",
                    ));
                };
                if !wrapped_sell {
                    return Err(PlacementError::InvalidTransaction(
                        "wrap steps apply only to orders selling native SOL",
                    ));
                }
                if account != intent.sell.token_account {
                    return Err(PlacementError::InvalidTransaction(
                        "the sync must target the sell token account",
                    ));
                }
                Ok(PreparationStep::WrapSync { token_program })
            }
            Ok(TokenInstruction::Approve { amount }) => {
                let [source, delegate, owner] = accounts[..] else {
                    return Err(PlacementError::InvalidTransaction(
                        "an approve names a source, a delegate, and an owner",
                    ));
                };
                approve_step(state_pda, intent, source, delegate, owner, amount)
                    .map(|()| PreparationStep::Approve { token_program })
            }
            Ok(TokenInstruction::ApproveChecked { amount, .. }) => {
                let [source, mint, delegate, owner] = accounts[..] else {
                    return Err(PlacementError::InvalidTransaction(
                        "a checked approve names a source, a mint, a delegate, and an owner",
                    ));
                };
                if mint != intent.sell.mint {
                    return Err(PlacementError::InvalidTransaction(
                        "the approve must cover the sell mint",
                    ));
                }
                approve_step(state_pda, intent, source, delegate, owner, amount)
                    .map(|()| PreparationStep::Approve { token_program })
            }
            _ => Err(PlacementError::InvalidTransaction(
                "only approve and sync-native are accepted from the token program",
            )),
        }
    } else if *program == spl_associated_token_account_interface::program::ID {
        // `CreateIdempotent` is the data `[1]`. A plain `Create` reverts the
        // whole bundle once anyone creates the account first.
        if instruction.data != [1] {
            return Err(PlacementError::InvalidTransaction(
                "only an idempotent account creation is accepted from the associated token program",
            ));
        }
        let [payer, account, owner, mint, system, token_program] = accounts[..] else {
            return Err(PlacementError::InvalidTransaction(
                "an account creation names six accounts",
            ));
        };
        if system != solana_system_interface::program::ID || !is_token_program(&token_program) {
            return Err(PlacementError::InvalidTransaction(
                "the account creation must reference the system and token programs",
            ));
        }
        if wrapped_sell && account == intent.sell.token_account && mint == intent.sell.mint {
            // An order sells its owner's funds, so the wSOL account is theirs.
            if owner != intent.owner {
                return Err(PlacementError::InvalidTransaction(
                    "the created sell token account must belong to the order owner",
                ));
            }
            // The rent of the sell account is never charged back, and
            // closing the account refunds it to the owner, so the owner
            // pays for it.
            if payer != intent.owner {
                return Err(PlacementError::InvalidTransaction(
                    "the sell token account creation must be paid by the order owner",
                ));
            }
            if account
                != get_associated_token_address_with_program_id(&owner, &mint, &token_program)
            {
                return Err(PlacementError::InvalidTransaction(
                    "the created sell token account must be the owner's associated token account",
                ));
            }
            Ok(PreparationStep::WrapCreate { token_program })
        } else if let Asset::TokenProgram(buy) = &intent.buy
            && account == buy.token_account
            && mint == buy.mint
        {
            // The settlement creates a missing account itself at the owner's
            // associated address and charges the rent out of the fill; a
            // bundle creating it bills the funder instead, and a custom
            // receiver's account must exist already.
            Err(PlacementError::InvalidTransaction(
                "the bundle must not create the buy token account",
            ))
        } else {
            Err(PlacementError::InvalidTransaction(
                "the created account does not belong to the order",
            ))
        }
    } else {
        Err(PlacementError::InvalidTransaction(
            "an instruction targets a program outside the sponsored template",
        ))
    }
}

/// Pin a delegation to the order: the sell token account approves the
/// settlement state PDA for at least the sell amount, signed by the order
/// owner.
fn approve_step(
    state_pda: &Pubkey,
    intent: &OrderIntent,
    source: Pubkey,
    delegate: Pubkey,
    owner: Pubkey,
    amount: u64,
) -> Result<(), PlacementError> {
    if source != intent.sell.token_account {
        return Err(PlacementError::InvalidTransaction(
            "the approve must cover the sell token account",
        ));
    }
    if delegate != *state_pda {
        return Err(PlacementError::WrongDelegate);
    }
    if owner != intent.owner {
        return Err(PlacementError::InvalidTransaction(
            "the approve owner must be the order owner",
        ));
    }
    if amount < intent.sell_amount.get() {
        return Err(PlacementError::InsufficientAllowance);
    }
    Ok(())
}

/// Assemble the order row from the validated intent.
fn build_order(
    intent: OrderIntent,
    uid: solana_sdk::hash::Hash,
    order_pda: Pubkey,
) -> db::SponsoredOrder {
    let (buy_mint, buy_token_account) = intent.buy.encode();
    db::SponsoredOrder {
        uid: ByteArray(uid.to_bytes()),
        owner: ByteArray(intent.owner.to_bytes()),
        receiver: None,
        sell_token: ByteArray(intent.sell.mint.to_bytes()),
        buy_token: ByteArray(buy_mint.to_bytes()),
        sell_token_account: ByteArray(intent.sell.token_account.to_bytes()),
        buy_token_account: ByteArray(buy_token_account.to_bytes()),
        sell_amount: intent.sell_amount.get(),
        buy_amount: intent.buy_amount.get(),
        valid_to: intent.valid_to,
        kind: match intent.flags.kind {
            IntentOrderKind::Sell => OrderKind::Sell,
            IntentOrderKind::Buy => OrderKind::Buy,
        },
        partially_fillable: intent.flags.partially_fillable,
        app_data: ByteArray(intent.app_data),
        order_pda: ByteArray(order_pda.to_bytes()),
        presigned_transaction: Vec::new(),
        last_valid_block_height: 0,
    }
}

#[cfg(test)]
mod tests {
    use {super::*, cow_solana_rpc::RpcRequest};

    /// A mock RPC answering the blockhash probes with `answers`, in order.
    fn validity_answers<const N: usize>(answers: [bool; N]) -> SolanaRPC {
        SolanaRPC::new_mock_with_mocks_map(
            answers
                .into_iter()
                .map(|valid| {
                    (
                        RpcRequest::IsBlockhashValid,
                        serde_json::json!({
                            "context": { "slot": 1u64, "apiVersion": "2.0.0" },
                            "value": valid,
                        }),
                    )
                })
                .collect(),
        )
    }

    /// A client reading a node ahead of ours signs a blockhash our node has
    /// processed and confirms a moment later, so placement waits for it.
    #[tokio::test]
    async fn a_blockhash_the_node_confirms_within_the_catch_up_is_valid() {
        let rpc = validity_answers([false, true, false, true]);
        let valid = blockhash_valid(&rpc, &Hash::default(), Duration::from_secs(2)).await;
        assert!(valid.unwrap());
    }

    /// The wait is bounded: a blockhash the node processed but still has not
    /// confirmed when the window closes is refused.
    #[tokio::test]
    async fn a_blockhash_unconfirmed_after_the_catch_up_is_refused() {
        let rpc = validity_answers([false, true, false, false, false, false]);
        let valid = blockhash_valid(&rpc, &Hash::default(), Duration::from_millis(300)).await;
        assert!(!valid.unwrap());
    }

    /// A blockhash the node does not know even at processed commitment is
    /// refused at once. The mock has no third answer, so a poll would fail.
    #[tokio::test]
    async fn a_blockhash_unknown_at_processed_is_refused_without_waiting() {
        let rpc = validity_answers([false, false]);
        let valid = blockhash_valid(&rpc, &Hash::default(), Duration::from_secs(2)).await;
        assert!(!valid.unwrap());
    }

    #[test]
    fn a_header_without_exactly_two_required_signers_is_rejected() {
        let funder = Pubkey::new_unique();
        let sponsoring = Sponsoring {
            funder,
            settlement_program: Pubkey::new_unique(),
            rpc: validity_answers([]),
            max_priority_fee_lamports: 0,
            mints: Default::default(),
            blockhash_catch_up: Duration::ZERO,
        };
        for signers in [1, 3] {
            let mut message = solana_sdk::message::Message::new_with_blockhash(
                &[],
                Some(&funder),
                &Hash::new_unique(),
            );
            message.header.num_required_signatures = signers;
            let transaction = VersionedTransaction {
                signatures: Vec::new(),
                message: VersionedMessage::Legacy(message),
            };
            std::assert_matches!(
                validate(&sponsoring, &transaction, ValidationParameters::default()),
                Err(PlacementError::InvalidTransaction(
                    "a creation transaction must have exactly two required signers: the funder \
                     and the owner"
                ))
            );
        }
    }

    fn set_limit(units: u32) -> Vec<u8> {
        std::iter::once(2u8)
            .chain(units.to_le_bytes())
            .collect::<Vec<_>>()
    }

    fn set_price(micro_lamports: u64) -> Vec<u8> {
        std::iter::once(3u8)
            .chain(micro_lamports.to_le_bytes())
            .collect::<Vec<_>>()
    }

    /// The fee is the product, so a steep price over few units stays cheap
    /// while a modest price over the whole compute ceiling does not.
    #[test]
    fn the_fee_is_the_price_times_the_limit() {
        let mut steep = ComputeBudget::default();
        steep.read(&set_price(1_000_000)).unwrap();
        steep.read(&set_limit(20_000)).unwrap();
        assert_eq!(steep.max_priority_fee_lamports(), 20_000);

        let mut wide = ComputeBudget::default();
        wide.read(&set_price(1_000)).unwrap();
        wide.read(&set_limit(MAX_COMPUTE_UNIT_LIMIT)).unwrap();
        assert_eq!(wide.max_priority_fee_lamports(), 1_400);
    }

    /// No price means no priority fee. A price without a limit is priced at
    /// the ceiling, since the transaction may consume up to it.
    #[test]
    fn an_undeclared_limit_is_priced_at_the_ceiling() {
        assert_eq!(ComputeBudget::default().max_priority_fee_lamports(), 0);

        let mut priced = ComputeBudget::default();
        priced.read(&set_price(1_000_000)).unwrap();
        assert_eq!(priced.max_priority_fee_lamports(), 1_400_000);
    }

    /// The runtime rejects a repeated compute-budget instruction, so pricing
    /// the transaction off the first one would read a value that never runs.
    #[test]
    fn a_repeated_compute_budget_is_rejected() {
        let mut budget = ComputeBudget::default();
        budget.read(&set_price(10)).unwrap();
        assert!(budget.read(&set_price(20)).is_err());

        let mut budget = ComputeBudget::default();
        budget.read(&set_limit(10)).unwrap();
        assert!(budget.read(&set_limit(20)).is_err());
    }

    /// A truncated payload is refused rather than read as a smaller number.
    #[test]
    fn a_malformed_payload_is_rejected() {
        let mut budget = ComputeBudget::default();
        assert!(budget.read(&[3, 1, 2, 3]).is_err());
        assert!(budget.read(&[2, 1]).is_err());
        // Variants that cost the funder nothing are ignored, not parsed.
        assert!(budget.read(&[1, 0, 0, 4, 0]).is_ok());
    }

    fn quote(sell_amount: u64, buy_amount: u64, execution_cost: u64) -> db::OrderQuote {
        db::OrderQuote {
            quote_id: 1,
            sell_amount: sell_amount.into(),
            buy_amount: buy_amount.into(),
            execution_cost,
            solver: ByteArray([0; 32]),
            verified: false,
        }
    }

    /// A sell order is quoted for the amount it sells whole, a buy order for
    /// the amount it buys, both paid into the order's buy token account.
    #[test]
    fn a_fresh_quote_asks_for_the_orders_fixed_amount() {
        let order = db::SponsoredOrder {
            uid: ByteArray([1; 32]),
            owner: ByteArray([2; 32]),
            receiver: None,
            sell_token: ByteArray([3; 32]),
            buy_token: ByteArray([4; 32]),
            sell_token_account: ByteArray([5; 32]),
            buy_token_account: ByteArray([6; 32]),
            sell_amount: 1_000,
            buy_amount: 2_000,
            valid_to: 100,
            kind: OrderKind::Sell,
            partially_fillable: false,
            app_data: ByteArray([7; 32]),
            order_pda: ByteArray([8; 32]),
            presigned_transaction: vec![],
            last_valid_block_height: 0,
        };
        let request = quote_request(&(&order).into());
        assert_eq!(request.from, Pubkey::new_from_array([2; 32]));
        assert_eq!(request.receiver, Some(Pubkey::new_from_array([6; 32])));
        assert!(matches!(
            request.side,
            dto::Side::Sell {
                sell_amount: dto::SellAmount::BeforeFee { value: 1_000 }
            }
        ));
        assert_eq!(request.price_quality, dto::PriceQuality::Verified);
        let buy = quote_request(&db::UnquotedOrder {
            kind: OrderKind::Buy,
            ..(&order).into()
        });
        assert!(matches!(
            buy.side,
            dto::Side::Buy {
                buy_amount_after_fee: 2_000
            }
        ));
    }

    /// At the quote, or asking less buy for the sell (slippage), the order
    /// is in market. Asking more buy, or offering less sell, it is not. No
    /// quote, or a quote amount past `u64`, is never in market.
    #[test]
    fn an_order_is_in_market_when_it_asks_no_better_than_its_quote() {
        let quote_1000_for_2000 = quote(1_000, 2_000, 0);
        let position =
            |sell, buy| MarketPosition::of(OrderKind::Sell, sell, buy, Some(&quote_1000_for_2000));
        assert_eq!(position(1_000, 2_000), MarketPosition::InMarket);
        assert_eq!(position(1_000, 1_900), MarketPosition::InMarket);
        assert_eq!(position(1_100, 2_000), MarketPosition::InMarket);
        assert_eq!(position(1_000, 2_001), MarketPosition::OutOfMarket);
        assert_eq!(position(999, 2_000), MarketPosition::OutOfMarket);
        assert_eq!(
            MarketPosition::of(OrderKind::Sell, 1_000, 2_000, None),
            MarketPosition::OutOfMarket
        );
        let past_u64 = db::OrderQuote {
            sell_amount: "18446744073709551616".parse().unwrap(),
            ..quote(1_000, 2_000, 0)
        };
        assert_eq!(
            MarketPosition::of(OrderKind::Sell, 1_000, 2_000, Some(&past_u64)),
            MarketPosition::OutOfMarket
        );
    }

    /// The quote's cost comes out of the side the order does not fix: a sell
    /// order is promised the route's buy amount less the cost, a buy order
    /// pays the route's sell amount plus the cost. A cost the amount cannot
    /// absorb leaves the order out of market.
    #[test]
    fn the_quotes_cost_comes_out_of_the_side_the_order_does_not_fix() {
        let costing_100 = quote(1_000, 2_000, 100);
        let sell = |sell, buy| MarketPosition::of(OrderKind::Sell, sell, buy, Some(&costing_100));
        assert_eq!(sell(1_000, 1_900), MarketPosition::InMarket);
        assert_eq!(sell(1_000, 1_901), MarketPosition::OutOfMarket);
        let buy = |sell, buy| MarketPosition::of(OrderKind::Buy, sell, buy, Some(&costing_100));
        assert_eq!(buy(1_100, 2_000), MarketPosition::InMarket);
        assert_eq!(buy(1_099, 2_000), MarketPosition::OutOfMarket);

        let swallowed = quote(1_000, 2_000, 2_001);
        assert_eq!(
            MarketPosition::of(OrderKind::Sell, 1_000, 1, Some(&swallowed)),
            MarketPosition::OutOfMarket
        );
        let overflowing = quote(1_000, 2_000, u64::MAX);
        assert_eq!(
            MarketPosition::of(OrderKind::Buy, u64::MAX, 1, Some(&overflowing)),
            MarketPosition::OutOfMarket
        );
    }

    #[test]
    fn transaction_is_an_alias_of_partially_signed_tx() {
        let params: Params =
            serde_json::from_value(serde_json::json!({ "transaction": "AQID" })).unwrap();
        assert_eq!(params.partially_signed_tx, [1, 2, 3]);
    }
}
