//! Background websocket stream of eth_call-style state overrides for
//! live-quote venues whose current price lives in maker memory rather than
//! committed on-chain state (e.g. Titan propAMMs). Applied on top of latest
//! state during settlement gas estimation and trade verification so pAMM
//! routes simulate against their current in-memory state instead of stale
//! previous-block state.
//!
//! Terminology used below, none of which the venue's own docs name:
//! * *frame* — one websocket message: one venue's overrides for the block the
//!   builder is about to build.
//! * *lane* — one storage slot of the shared registry, holding one venue's live
//!   quote for one token pair and direction. Venues quote a lane at most once
//!   per block and leave the ones they aren't quoting alone.
//! * *stamp* — the bytes of a lane's word holding the timestamp of the block
//!   the quote is meant for. The venue reverts (`StaleUpdate()`,
//!   `FeedStalled()`) unless it matches the timestamp of the block the call
//!   runs in; the remaining bytes are the maker's price. Where in the word the
//!   stamp sits and what it counts differs per venue.
//!
//! Which words are stamps is never guessed from their contents: the block a
//! frame quotes for is named in the frame, and the timestamp that block will
//! carry is projected from the chain itself, so the value to look for is known
//! before the words are read. Only *where* a word carries that value is
//! searched for, which is what keeps the layout of each venue's word out of
//! this module.

use {
    alloy_primitives::{Address, B256, U256, map::B256Map},
    alloy_rpc_types::{
        BlockOverrides,
        state::{AccountOverride, StateOverride},
    },
    configs::simulator::StateOverrideStream as Config,
    ethrpc::block_stream::{BlockInfo, CurrentBlockWatcher},
    futures::{SinkExt, StreamExt},
    prometheus::{IntCounter, IntCounterVec, IntGauge},
    serde::Deserialize,
    std::{
        collections::{BTreeMap, VecDeque},
        sync::Arc,
        time::{Duration, Instant},
    },
    tokio::sync::watch,
    tokio_tungstenite::tungstenite::Message,
};

/// The units a venue may keep its stamp in, along with the width of the field
/// holding it. A wider field holding the same value only adds leading zero
/// bytes, so it is found and rewritten through its significant bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    /// Four bytes of unix seconds, as Fermi leads its words with.
    Seconds,
    /// Six bytes of unix milliseconds, as Metric keeps at the end of its words.
    Millis,
}

impl Unit {
    const ALL: [Unit; 2] = [Unit::Seconds, Unit::Millis];

    /// Width in bytes of a field holding this unit.
    const fn width(self) -> usize {
        match self {
            Unit::Seconds => 4,
            Unit::Millis => 6,
        }
    }

    /// Whether `field` (exactly `width()` bytes, big-endian) holds a timestamp
    /// that has to move into the simulated block: `quoted_at` itself, or any
    /// second after `simulated_at` up to `quoted_at`.
    fn holds_timestamp(self, field: &[u8], quoted_at: u32, simulated_at: u64) -> bool {
        // u64::from_be_bytes() but with &[u8] instead of [u8; 8]
        let value = field
            .iter()
            .fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
        let seconds = match self {
            Unit::Seconds => value,
            Unit::Millis => value / 1000,
        };
        let quoted_at = u64::from(quoted_at);
        seconds == quoted_at || (simulated_at < seconds && seconds <= quoted_at)
    }

    /// Writes `timestamp` (unix seconds) into `field` in this unit.
    ///
    /// Sub-second precision is dropped, because the only thing the venue can
    /// compare against is the block timestamp, which is whole seconds.
    fn write(self, timestamp: u64, field: &mut [u8]) {
        let value = match self {
            Unit::Seconds => timestamp,
            Unit::Millis => timestamp * 1000,
        };
        field.copy_from_slice(&value.to_be_bytes()[8 - self.width()..]);
    }
}

/// The fields of `word` holding a timestamp after `simulated_at` up to
/// `quoted_at` (see [`Unit::holds_timestamp`]), as (offset, unit) pairs.
///
/// We never match both units, since the same timestamp (base 10) interpreted in
/// seconds and milliseconds bytes (base 16) never share any bytes.
fn find_stamps(
    word: &B256,
    quoted_at: u32,
    simulated_at: u64,
) -> impl Iterator<Item = (usize, Unit)> + '_ {
    Unit::ALL.into_iter().flat_map(move |unit| {
        word.windows(unit.width())
            .enumerate()
            .filter(move |(_, field)| unit.holds_timestamp(field, quoted_at, simulated_at))
            .map(move |(offset, _)| (offset, unit))
    })
}

/// Whether `word` carries `quoted_at` anywhere, in any unit.
fn carries_stamp(word: &B256, quoted_at: u32) -> bool {
    // Simulated at `quoted_at` itself, no second lies in between, so only
    // `quoted_at` matches.
    find_stamps(word, quoted_at, u64::from(quoted_at))
        .next()
        .is_some()
}

/// Rewrites every field of `word` holding a timestamp after `simulated_at` up
/// to `quoted_at` to `simulated_at`, in the unit and at the offset the venue
/// keeps it. Words carrying no such timestamp are left untouched.
///
/// Every match is rewritten rather than just the first. We wouldn't know which
/// one to override. We could bail in this case, but the result would be the
/// same as the worst case outcome for wrongly overriding a non-timestamp
/// related field; simulation would fail. Several matches are logged either way,
/// so a venue keeping more than one copy of its stamp — or a coincidence
/// actually happening — is visible rather than inferred from a quote that
/// mysteriously stopped verifying.
fn restamp_word(word: &mut B256, quoted_at: u32, simulated_at: u64) {
    let fields: Vec<_> = find_stamps(word, quoted_at, simulated_at).collect();
    if fields.len() > 1 {
        tracing::warn!(
            ?word,
            quoted_at,
            simulated_at,
            "word carries several fields reading as timestamp; restamping all of them"
        );
    }
    for (offset, unit) in fields {
        unit.write(simulated_at, &mut word[offset..offset + unit.width()]);
    }
}

/// How many recent block gaps are kept to infer the chain's block spacing. A
/// handful is enough to see past a slot nobody proposed, and few enough that a
/// chain which respaces its blocks is followed within a few of them.
const SPACING_SAMPLES: usize = 4;

const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// State overrides delivered some point in time.
#[derive(Clone)]
struct Snapshot {
    overrides: StateOverride,
    /// Block the builder is about to build, typically head + 1.
    block_number: u64,
    /// Projected timestamp of that block. The newest stamp found in storage
    /// can belong to an older block if no venue has requoted a lane yet.
    block_timestamp: Option<u32>,
    /// Newest stamp found in the venue words, used for restamping at head.
    stamp: Option<u32>,
    received_at: Option<Instant>,
}

#[derive(Clone)]
pub struct SimulationOverrides(Arc<Inner>);

struct Inner {
    snapshots: watch::Receiver<Snapshot>,
    max_age: Duration,
}

impl std::fmt::Debug for SimulationOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimulationOverrides")
            .field("max_age", &self.0.max_age)
            .finish()
    }
}

impl SimulationOverrides {
    /// Returns the live state overrides adjusted for a simulation running at
    /// `block` with `timestamp`, or `None` (callers omit the RPC override
    /// param entirely) when the stream can't serve that context.
    ///
    /// Frames describe the block the builder is about to build, so a snapshot
    /// ahead of the simulated block is the normal case: its freshness stamp is
    /// rewritten to `timestamp` so the venue accepts the quote in the context
    /// it is actually evaluated in. A snapshot *behind* the simulated block is
    /// withheld instead, because the maker has already moved on from the price
    /// it carries.
    pub fn overrides_for(&self, block: u64, timestamp: u64) -> Option<StateOverride> {
        let snapshot = self.snapshot(block, false)?;
        Some(restamp(snapshot.overrides, snapshot.stamp, timestamp))
    }

    /// Returns the unmodified state and the EVM block it was quoted for.
    /// Both overrides must be applied together on top of state at `head`.
    pub fn quote_overrides(&self, head: u64) -> Option<(StateOverride, BlockOverrides)> {
        let snapshot = self.snapshot(head, true)?;
        let block = BlockOverrides::default()
            .with_number(U256::from(snapshot.block_number))
            .with_time(snapshot.block_timestamp?.into());
        Some((snapshot.overrides, block))
    }

    fn snapshot(&self, block: u64, require_timestamp: bool) -> Option<Snapshot> {
        let metrics = Metrics::get();
        // Holding this borrow blocks the stream task from publishing, so it is
        // released before the copy is restamped.
        let snapshot = {
            let snapshot = self.0.snapshots.borrow();
            let Some(received_at) = snapshot.received_at else {
                metrics.record_override_result(OverrideResult::Empty);
                return None;
            };
            if received_at.elapsed() > self.0.max_age {
                metrics.record_override_result(OverrideResult::TooOld);
                return None;
            }
            if snapshot.block_number < block {
                metrics.record_override_result(OverrideResult::WrongBlock);
                return None;
            }
            if snapshot.overrides.is_empty()
                || (require_timestamp && snapshot.block_timestamp.is_none())
            {
                metrics.record_override_result(OverrideResult::Empty);
                return None;
            }
            snapshot.clone()
        };
        metrics.record_override_result(OverrideResult::Fresh);
        Some(snapshot)
    }
}

/// Moves the lanes quoted for `quoted_at` into the simulated block by
/// rewriting their stamp to `simulated_at`.
///
/// Only timestamps after `simulated_at` up to `quoted_at` are rewritten. A lane
/// the maker did not requote keeps its older stamp and stays dead, so the venue
/// rejects it exactly as it would on chain; rewriting it too would forge
/// liveness for a price nobody is quoting. Only the stamp bytes are touched,
/// never the price bytes next to them.
fn restamp(
    mut overrides: StateOverride,
    quoted_at: Option<u32>,
    simulated_at: u64,
) -> StateOverride {
    let Some(quoted_at) = quoted_at else {
        return overrides;
    };
    for account in overrides.values_mut() {
        let words = [account.state.as_mut(), account.state_diff.as_mut()];
        for word in words.into_iter().flatten().flat_map(B256Map::values_mut) {
            restamp_word(word, quoted_at, simulated_at);
        }
    }
    overrides
}

/// One message of Titan's `pamm_quote_stream_v2`: the newest quotes of any
/// number of venues.
#[derive(Debug, Deserialize)]
struct Frame {
    venues: Vec<Venue>,
}

/// One venue's overrides for the block the builder is about to build.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Venue {
    quote_address: Address,
    block_number: Option<u64>,
    state_override: StateOverride,
}

/// Infers how far apart the chain spaces its blocks — 12s on mainnet, 5s on
/// Gnosis, 2s on Base — from the blocks it actually produces.
///
/// Consecutive blocks are one spacing apart; the exception is a slot nobody
/// proposed, which widens that one gap to a multiple without moving either
/// block off the grid. Taking the smallest of the last few gaps rather than the
/// newest is what keeps such a slot from being mistaken for a wider chain: a
/// widened gap never wins while a normal one is still in the window.
///
/// An estimate that is nonetheless too wide — every gap seen so far widened —
/// only makes the projected stamp overshoot and match no word, which withholds
/// restamping rather than corrupting it.
#[derive(Default)]
struct BlockSpacing {
    gaps: VecDeque<u64>,
    last: Option<BlockInfo>,
}

impl BlockSpacing {
    /// Records the gap `head` opened over the block seen before it. Repeats of
    /// the same head, and blocks arriving out of order, carry no gap to learn
    /// from and are dropped.
    fn observe(&mut self, head: &BlockInfo) {
        let Some(last) = self.last.replace(*head) else {
            return;
        };
        if head.number <= last.number {
            return;
        }
        let Some(gap) = head.timestamp.checked_sub(last.timestamp) else {
            return;
        };
        if gap == 0 {
            return;
        }
        if self.gaps.len() == SPACING_SAMPLES {
            self.gaps.pop_front();
        }
        self.gaps.push_back(gap);
    }

    /// The inferred spacing, or `None` until a gap has been seen.
    fn get(&self) -> Option<u64> {
        self.gaps.iter().copied().min()
    }
}

/// Timestamp the lanes quoted for `block` carry, projected from the newest
/// block seen and the chain's spacing.
///
/// A stamp is just the timestamp the block being built will have, so a recent
/// block is enough to project it. Going through block numbers rather than the
/// slot a frame names is what keeps this chain-agnostic: it needs no beacon
/// genesis to anchor slots against, and stays meaningful on chains that have no
/// slots at all.
fn quoted_at(head: &BlockInfo, block: u64, spacing: u64) -> Option<u32> {
    let ahead = block.checked_sub(head.number)?;
    let timestamp = ahead.checked_mul(spacing)?.checked_add(head.timestamp)?;
    u32::try_from(timestamp).ok()
}

/// Spawns a new background task that streams state override updates
/// into the return [`SimulationOverrides`] instance.
///
/// `blocks` is read to learn the timestamp the block a frame quotes for will
/// carry, which is the stamp its fresh lanes hold.
pub fn spawn_pamm_stream(cfg: &Config, blocks: CurrentBlockWatcher) -> SimulationOverrides {
    let (sender, receiver) = watch::channel(Snapshot {
        overrides: StateOverride::default(),
        block_number: 0,
        block_timestamp: None,
        stamp: None,
        received_at: None,
    });

    let ws_url = cfg.ws_url.clone();
    tokio::spawn(async move {
        run_stream(ws_url, blocks, sender).await;
    });

    SimulationOverrides(Arc::new(Inner {
        snapshots: receiver,
        max_age: cfg.max_age,
    }))
}

async fn run_stream(
    ws_url: url::Url,
    blocks: CurrentBlockWatcher,
    sender: watch::Sender<Snapshot>,
) {
    let mut backoff = MIN_BACKOFF;
    let mut venues = Venues::default();
    let mut spacing = BlockSpacing::default();
    let mut last_block_number = 0u64;

    loop {
        match tokio_tungstenite::connect_async(ws_url.as_str()).await {
            Ok((ws_stream, _)) => {
                let (mut write, mut read) = ws_stream.split();
                tracing::debug!(url = %ws_url, "state-override stream connected");

                while let Some(message) = read.next().await {
                    let message = match message {
                        Ok(message) => message,
                        Err(err) => {
                            tracing::warn!(?err, "state-override stream read error");
                            break;
                        }
                    };

                    if let Message::Close(close) = &message {
                        tracing::warn!(?close, "state-override stream closed by server");
                    }
                    if !message.is_text() && !message.is_binary() {
                        continue;
                    }

                    Metrics::get().frames_received.inc();
                    match serde_json::from_slice::<Frame>(&message.into_data()) {
                        Ok(frame) => {
                            // Reset only on a usable frame: a server that
                            // accepts and then closes at once would otherwise
                            // be redialled four times a second.
                            backoff = MIN_BACKOFF;
                            // Frames arrive many times a second, so sampling
                            // the watcher here sees every block the node
                            // reports without a stream of its own to poll.
                            let head = *blocks.borrow();
                            spacing.observe(&head);
                            let timestamp =
                                |block| spacing.get().and_then(|gap| quoted_at(&head, block, gap));
                            for venue in frame.venues {
                                let block = venue.block_number.unwrap_or(last_block_number);
                                last_block_number = last_block_number.max(block);
                                venues.update(venue, timestamp(block));
                            }
                            publish(
                                &venues,
                                last_block_number,
                                timestamp(last_block_number),
                                &sender,
                            );
                        }
                        Err(err) => {
                            Metrics::get().parse_failures.inc();
                            tracing::debug!(?err, "state-override stream frame parse error");
                        }
                    }
                }

                let _ = write.close().await;
            }
            Err(err) => {
                tracing::warn!(?err, url = %ws_url, "state-override stream connect failed");
            }
        }

        Metrics::get().reconnects.inc();
        tracing::debug!(?backoff, "state-override stream reconnecting");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

struct Quotes {
    overrides: StateOverride,
    /// Block timestamp this venue's freshly quoted lanes are stamped with,
    /// when its newest frame quoted any.
    stamp: Option<u32>,
}

/// The newest frame of every venue seen so far.
#[derive(Default)]
struct Venues(BTreeMap<Address, Quotes>);

impl Venues {
    /// Replaces the venue's quotes with the ones it just sent, recording
    /// whether they are stamped `quoted_at` — the timestamp of the block the
    /// venue quotes for.
    ///
    /// A venue sends its whole set of lanes, including the ones it did not
    /// requote this block, so its previous quotes are dropped rather than
    /// merged: accumulating would keep lanes of a venue that has gone away
    /// alive forever.
    fn update(&mut self, venue: Venue, quoted_at: Option<u32>) {
        let overrides = venue.state_override;
        let stamp =
            quoted_at.filter(|stamp| words(&overrides).any(|word| carries_stamp(word, *stamp)));
        self.0
            .insert(venue.quote_address, Quotes { overrides, stamp });
    }

    /// Folds every venue's newest frame into one override set, along with the
    /// newest stamp any of them quoted.
    ///
    /// Every venue keeps its lanes in the same shared registry account and a
    /// frame only ever carries its own, so storage is merged word by word:
    /// inserting the account wholesale would drop the other venues' lanes.
    fn fold(&self) -> (StateOverride, Option<u32>) {
        let mut overrides = StateOverride::default();
        let mut stamp = None;
        for quotes in self.0.values() {
            stamp = stamp.max(quotes.stamp);
            for (account, account_override) in &quotes.overrides {
                merge_account(
                    overrides.entry(*account).or_default(),
                    account_override.clone(),
                );
            }
        }
        (overrides, stamp)
    }
}

fn words(overrides: &StateOverride) -> impl Iterator<Item = &B256> {
    overrides.values().flat_map(|account| {
        [account.state.as_ref(), account.state_diff.as_ref()]
            .into_iter()
            .flatten()
            .flat_map(B256Map::values)
    })
}

/// Folds `update` into `target`. A frame only ever carries the fields its own
/// venue set, so a field it leaves out means "unchanged", not "cleared" — the
/// same account is described by several venues' frames.
fn merge_account(target: &mut AccountOverride, update: AccountOverride) {
    let AccountOverride {
        balance,
        nonce,
        code,
        state,
        state_diff,
        move_precompile_to,
    } = update;
    target.balance = balance.or(target.balance);
    target.nonce = nonce.or(target.nonce);
    target.code = code.or_else(|| target.code.take());
    target.move_precompile_to = move_precompile_to.or(target.move_precompile_to);
    merge_words(&mut target.state, state);
    merge_words(&mut target.state_diff, state_diff);
}

fn merge_words(target: &mut Option<B256Map<B256>>, update: Option<B256Map<B256>>) {
    let Some(update) = update else {
        return;
    };
    target.get_or_insert_default().extend(update);
}

fn publish(
    venues: &Venues,
    block_number: u64,
    block_timestamp: Option<u32>,
    sender: &watch::Sender<Snapshot>,
) {
    let (overrides, stamp) = venues.fold();
    Metrics::get()
        .venue_count
        .set(i64::try_from(overrides.len()).unwrap_or(i64::MAX));
    let snapshot = Snapshot {
        overrides,
        block_number,
        block_timestamp,
        stamp,
        received_at: Some(Instant::now()),
    };
    if let Err(err) = sender.send(snapshot) {
        tracing::warn!(?err, "receiver of state override updates dropped");
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Total state-override frames received from the websocket.
    frames_received: IntCounter,
    /// Frames that failed to parse.
    parse_failures: IntCounter,
    /// Reconnect attempts.
    reconnects: IntCounter,
    /// Cross-venue override conflicts (no longer incremented; frames are
    /// merged word by word, but kept for metric stability).
    merge_conflicts: IntCounter,
    /// Accounts in the merged state-override snapshot.
    venue_count: IntGauge,
    /// Simulations by whether overrides were applied, and why not if they
    /// weren't.
    #[metric(labels("result"))]
    simulations_with_overrides: IntCounterVec,
}

impl Metrics {
    fn get() -> &'static Metrics {
        Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
    }

    fn record_override_result(&self, result: OverrideResult) {
        self.simulations_with_overrides
            .with_label_values(&[result.as_str()])
            .inc();
    }
}

enum OverrideResult {
    Fresh,
    /// No frame arrived within the configured `max_age`.
    TooOld,
    /// The stream fell behind the block being simulated.
    WrongBlock,
    /// The stream has not published any override yet.
    Empty,
}

impl OverrideResult {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::TooOld => "too_old",
            Self::WrongBlock => "wrong_block",
            Self::Empty => "empty",
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy_primitives::address,
        alloy_provider::{Provider, network::TransactionBuilder},
        alloy_sol_types::{SolCall, SolValue, sol},
        futures::StreamExt,
        std::time::Duration,
        tokio::time::timeout,
    };

    /// Shared `PrioUpdateRegistry` every venue writes its lanes into.
    const REGISTRY: Address = address!("da7afeed01fe625cf15d187a19f94b45f00b8c5f");
    /// Width of the seconds stamp Fermi leads its words with.
    const STAMP_LEN: usize = Unit::Seconds.width();
    /// Bytes of a Metric word holding its milliseconds stamp.
    const MILLIS_STAMP: std::ops::Range<usize> = 25..31;
    /// Block the captured frames below quote for.
    const QUOTED_BLOCK: u64 = 25_475_333;
    /// Stamp their freshly quoted lanes carry: the timestamp `QUOTED_BLOCK`
    /// will have.
    const QUOTED_AT: u32 = 1_783_363_067;
    /// Mainnet's block spacing, which the captured frames were streamed at.
    const SPACING: u32 = 12;

    /// The chain head a frame quoting `QUOTED_BLOCK` is streamed against: the
    /// block before it, one spacing earlier.
    fn head() -> BlockInfo {
        BlockInfo {
            number: QUOTED_BLOCK - 1,
            timestamp: u64::from(QUOTED_AT - SPACING),
            ..Default::default()
        }
    }

    /// A block `number` blocks after `head()`, spaced as mainnet spaces them.
    fn block_after_head(number: u64) -> BlockInfo {
        let head = head();
        BlockInfo {
            number: head.number + number,
            timestamp: head.timestamp + number * u64::from(SPACING),
            ..Default::default()
        }
    }

    fn venue_with(
        venue: Address,
        account: Address,
        balance: Option<U256>,
        storage_slot: Option<B256>,
    ) -> Venue {
        let mut account_override = AccountOverride::default();
        if let Some(balance) = balance {
            account_override.balance = Some(balance);
        }
        if let Some(storage_slot) = storage_slot {
            let mut diff = B256Map::default();
            diff.insert(storage_slot, B256::ZERO);
            account_override.state_diff = Some(diff);
        }
        let mut state_override = StateOverride::default();
        state_override.insert(account, account_override);
        Venue {
            quote_address: venue,
            block_number: None,
            state_override,
        }
    }

    /// A registry word: freshness stamp in the leading bytes, maker price in
    /// the rest.
    fn word(stamp: u32, price: u8) -> B256 {
        let mut word = B256::from([price; 32]);
        word[..STAMP_LEN].copy_from_slice(&stamp.to_be_bytes());
        word
    }

    /// `venue` quoting `lanes` of the shared registry.
    fn registry_venue(venue: Address, lanes: &[(B256, B256)]) -> Venue {
        let account_override = AccountOverride {
            state_diff: Some(lanes.iter().copied().collect()),
            ..Default::default()
        };
        let mut state_override = StateOverride::default();
        state_override.insert(REGISTRY, account_override);
        Venue {
            quote_address: venue,
            block_number: None,
            state_override,
        }
    }

    /// The single venue a captured frame carries.
    fn venue_of(frame: &str) -> Venue {
        let mut frame: Frame = serde_json::from_str(frame).unwrap();
        assert_eq!(frame.venues.len(), 1);
        frame.venues.pop().unwrap()
    }

    fn lane(index: u8) -> B256 {
        B256::from([index; 32])
    }

    fn lanes_of(overrides: &StateOverride) -> &B256Map<B256> {
        overrides
            .get(&REGISTRY)
            .unwrap()
            .state_diff
            .as_ref()
            .unwrap()
    }

    #[test]
    fn frame_parses_verbatim_titan_sample() {
        // Captured from wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2,
        // plus the empty venue Titan also sends.
        let sample = r#"{"venues":[{"maker":"Kaliber","quoteAddress":"0xb8d4e06e3038b07b4376ba3020eabce69f673463","pricedAddresses":["0xb8d4e06e3038b07b4376ba3020eabce69f673463","0xf639cf213b63f7e77d699ff686d591c0ba55fc63"],"assetPairs":[{"token_1":"0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48","token_2":"0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"}],"pairSequences":[289294236775930721378413677],"slot":15682672,"blockNumber":26442876,"timestamp":1795016079179081678,"stateOverride":{"0xf639cf213b63f7e77d699ff686d591c0ba55fc63":{"balance":"0x0","nonce":"0x1","stateDiff":{"0x5f6f40f9f9889cf7f6ddcc76f464a1becf3be79a0abee0e17d2f489ec2860d47":"0x000000000000000000000000000000006afdc5970000004b0000000000089ded"}},"0xdb50d150637408220a6f528ea0d27863fdfb6654":{"balance":"0x15eb00b1d99a7f8","nonce":"0x8a"}}},
            {"maker":null,"quoteAddress":"0x38e6f145586043a030d02f1aa32eb55c65183a1d","pricedAddresses":["0x38e6f145586043a030d02f1aa32eb55c65183a1d"],"assetPairs":[],"pairSequences":[],"slot":15682672,"blockNumber":26442876,"timestamp":1795016079556147200,"stateOverride":{}}]}"#;
        let frame: Frame = serde_json::from_str(sample).unwrap();
        assert_eq!(frame.venues.len(), 2);

        let venue = &frame.venues[0];
        assert_eq!(
            venue.quote_address,
            address!("b8d4e06e3038b07b4376ba3020eabce69f673463")
        );
        assert_eq!(venue.block_number, Some(26442876));
        let account = address!("f639cf213b63f7e77d699ff686d591c0ba55fc63");
        let override_entry = venue.state_override.get(&account).unwrap();
        assert_eq!(override_entry.nonce, Some(1));
        assert!(override_entry.state_diff.is_some());
        assert!(frame.venues[1].state_override.is_empty());
    }

    #[test]
    fn v1_frame_is_rejected() {
        // The deprecated per-venue layout must count as a parse failure rather
        // than parse into a frame without venues.
        let v1 = r#"{"blockNumber":1,"0x1111111111111111111111111111111111111111":{"stateOverride":{}}}"#;
        assert!(serde_json::from_str::<Frame>(v1).is_err());
    }

    fn fold(quotes: Vec<Venue>) -> StateOverride {
        let mut venues = Venues::default();
        for venue in quotes {
            venues.update(venue, Some(QUOTED_AT));
        }
        venues.fold().0
    }

    #[test]
    fn a_venues_frame_replaces_its_previous_one() {
        let venue = address!("1111111111111111111111111111111111111111");
        let account = address!("2222222222222222222222222222222222222222");

        // A frame carries the venue's whole set of lanes, so what the newest
        // one leaves out is no longer being quoted and has to fall back to
        // committed on-chain state.
        let overrides = fold(vec![
            venue_with(venue, account, None, Some(B256::ZERO)),
            venue_with(venue, account, Some(U256::ZERO), None),
        ]);
        assert_eq!(overrides[&account].balance, Some(U256::ZERO));
        assert!(overrides[&account].state_diff.is_none());
    }

    #[test]
    fn venues_keep_each_others_accounts() {
        let venue_a = address!("1111111111111111111111111111111111111111");
        let venue_b = address!("3333333333333333333333333333333333333333");
        let account_a = address!("2222222222222222222222222222222222222222");
        let account_b = address!("4444444444444444444444444444444444444444");

        let overrides = fold(vec![
            venue_with(venue_a, account_a, None, Some(B256::ZERO)),
            venue_with(venue_b, account_b, None, Some(B256::ZERO)),
        ]);
        assert!(overrides.contains_key(&account_a));
        assert!(overrides.contains_key(&account_b));
    }

    #[test]
    fn a_venue_omitting_a_field_does_not_clear_anothers() {
        let venue_a = address!("1111111111111111111111111111111111111111");
        let venue_b = address!("3333333333333333333333333333333333333333");
        let shared = address!("2222222222222222222222222222222222222222");

        // Venue B describes the shared account without a balance, which means
        // "unchanged", not "cleared": it only ever states what it set itself.
        let overrides = fold(vec![
            venue_with(venue_a, shared, Some(U256::from(1)), None),
            venue_with(venue_b, shared, None, Some(B256::ZERO)),
        ]);
        assert_eq!(overrides[&shared].balance, Some(U256::from(1)));
        assert!(overrides[&shared].state_diff.is_some());
    }

    fn handle(receiver: watch::Receiver<Snapshot>, max_age: Duration) -> SimulationOverrides {
        SimulationOverrides(Arc::new(Inner {
            snapshots: receiver,
            max_age,
        }))
    }

    /// Handle over a snapshot built by folding `quotes` in order, as if every
    /// frame were quoting for `QUOTED_BLOCK`. Frames whose words carry no
    /// `QUOTED_AT` stamp are recognised as quoting nothing, exactly as in the
    /// stream.
    fn handle_for(quotes: Vec<Venue>, block_number: u64, max_age: Duration) -> SimulationOverrides {
        let mut venues = Venues::default();
        for venue in quotes {
            venues.update(venue, Some(QUOTED_AT));
        }
        let (overrides, stamp) = venues.fold();
        let (_sender, receiver) = watch::channel(Snapshot {
            overrides,
            block_number,
            block_timestamp: Some(QUOTED_AT),
            stamp,
            received_at: Some(Instant::now()),
        });
        handle(receiver, max_age)
    }

    fn non_empty_snapshot(block_number: u64, received_at: Instant) -> Snapshot {
        let mut overrides = StateOverride::default();
        overrides.insert(
            address!("1111111111111111111111111111111111111111"),
            AccountOverride::default(),
        );
        Snapshot {
            overrides,
            block_number,
            block_timestamp: Some(QUOTED_AT),
            stamp: None,
            received_at: Some(received_at),
        }
    }

    #[test]
    fn quote_overrides_preserve_the_snapshot_and_its_block() {
        let head = head();
        let target = block_after_head(2);
        let timestamp = quoted_at(&head, target.number, SPACING.into()).unwrap();
        let venue = registry_venue(
            Address::ZERO,
            &[
                (lane(1), word(timestamp, 0xaa)),
                (lane(2), word(QUOTED_AT, 0xbb)),
            ],
        );
        let expected = venue.state_override.clone();
        let mut venues = Venues::default();
        venues.update(venue, Some(timestamp));
        let (sender, receiver) = watch::channel(non_empty_snapshot(0, Instant::now()));
        publish(&venues, target.number, Some(timestamp), &sender);
        let stream = handle(receiver, Duration::from_secs(30));

        for block in head.number..=target.number {
            let (state, context) = stream.quote_overrides(block).unwrap();
            assert_eq!(state, expected);
            assert_eq!(context.number, Some(U256::from(target.number)));
            assert_eq!(context.time, Some(target.timestamp));
        }
    }

    #[test]
    fn quote_overrides_require_a_usable_snapshot() {
        let now = Instant::now();
        let snapshot = non_empty_snapshot(100, now);
        for invalid in [
            Snapshot {
                received_at: None,
                ..snapshot.clone()
            },
            non_empty_snapshot(100, now - Duration::from_secs(60)),
            Snapshot {
                overrides: StateOverride::default(),
                ..snapshot.clone()
            },
            non_empty_snapshot(98, now),
            Snapshot {
                block_timestamp: None,
                ..snapshot
            },
        ] {
            let (_, receiver) = watch::channel(invalid);
            assert!(
                handle(receiver, Duration::from_secs(30))
                    .quote_overrides(99)
                    .is_none()
            );
        }
    }

    #[test]
    fn overrides_withheld_when_stream_fell_behind() {
        // No frame arrived recently enough.
        let (_sender, receiver) = watch::channel(non_empty_snapshot(
            100,
            Instant::now() - Duration::from_millis(100),
        ));
        assert!(
            handle(receiver, Duration::from_millis(50))
                .overrides_for(99, 1000)
                .is_none()
        );

        // The stream fell behind: it still describes block 100 while block 105
        // is being simulated, so the maker has moved on from its price.
        let (_sender, receiver) = watch::channel(non_empty_snapshot(100, Instant::now()));
        assert!(
            handle(receiver, Duration::from_secs(30))
                .overrides_for(105, 1000)
                .is_none()
        );
    }

    #[test]
    fn overrides_withheld_when_nothing_published() {
        // Nothing published yet.
        let (_sender, receiver) = watch::channel(Snapshot {
            overrides: StateOverride::default(),
            block_number: 100,
            block_timestamp: Some(QUOTED_AT),
            stamp: None,
            received_at: Some(Instant::now()),
        });
        assert!(
            handle(receiver, Duration::from_secs(30))
                .overrides_for(99, 1000)
                .is_none()
        );
    }

    #[test]
    fn snapshot_ahead_of_simulated_block_is_served() {
        // Frames name the block the builder is about to build, so the snapshot
        // being one ahead of the simulated block is the normal case.
        let (_sender, receiver) = watch::channel(non_empty_snapshot(100, Instant::now()));
        assert!(
            handle(receiver, Duration::from_secs(30))
                .overrides_for(99, 1000)
                .is_some()
        );
    }

    #[test]
    fn quoted_lanes_are_restamped_to_the_simulated_block() {
        let venue = address!("1111111111111111111111111111111111111111");
        let stamp = QUOTED_AT;
        let simulated_at = stamp - 12;

        let handle = handle_for(
            vec![registry_venue(
                venue,
                &[(lane(1), word(stamp, 0xaa)), (lane(2), word(stamp, 0xbb))],
            )],
            100,
            Duration::from_secs(30),
        );

        let overrides = handle.overrides_for(99, simulated_at.into()).unwrap();
        let lanes = lanes_of(&overrides);
        assert_eq!(lanes[&lane(1)], word(simulated_at, 0xaa));
        assert_eq!(lanes[&lane(2)], word(simulated_at, 0xbb));
    }

    #[test]
    fn lane_not_requoted_keeps_its_stale_stamp() {
        let venue = address!("1111111111111111111111111111111111111111");
        let stamp = QUOTED_AT;
        let previous = QUOTED_AT - SPACING;
        let simulated_at = stamp - 12;

        // The venue still carries lane 2 in its frame, but stamped for the
        // previous slot: it is not quoting that pair for this block.
        let handle = handle_for(
            vec![registry_venue(
                venue,
                &[
                    (lane(1), word(stamp, 0xcc)),
                    (lane(2), word(previous, 0xbb)),
                ],
            )],
            100,
            Duration::from_secs(30),
        );

        let overrides = handle.overrides_for(99, simulated_at.into()).unwrap();
        let lanes = lanes_of(&overrides);
        assert_eq!(lanes[&lane(1)], word(simulated_at, 0xcc));
        // Lane 2 must stay dead: forging liveness for it would quote a price
        // the maker is no longer offering.
        assert_eq!(lanes[&lane(2)], word(previous, 0xbb));
    }

    #[test]
    fn restamping_leaves_every_other_byte_untouched() {
        let mut venues = Venues::default();
        venues.update(venue_of(FERMI_FRAME), Some(QUOTED_AT));
        let (overrides, stamp) = venues.fold();
        assert_eq!(stamp, Some(QUOTED_AT));

        let simulated_at = QUOTED_AT - SPACING;
        let original = overrides.clone();
        let restamped = restamp(overrides, stamp, simulated_at.into());

        // Only the stamp bytes of the registry words moved; the maker's price
        // bytes and every other account are byte-identical.
        let (before, after) = (lanes_of(&original), lanes_of(&restamped));
        assert_eq!(before.len(), after.len());
        for (lane, before) in before {
            let after = after[lane];
            assert_eq!(&after[..STAMP_LEN], &simulated_at.to_be_bytes());
            assert_eq!(after[STAMP_LEN..], before[STAMP_LEN..]);
        }
        for (account, before) in &original {
            if *account != REGISTRY {
                assert_eq!(&restamped[account], before);
            }
        }
    }

    #[test]
    fn millisecond_stamp_elsewhere_in_the_word_is_recognised() {
        // This venue leads its word with bytes that read as a plausible unix
        // timestamp (2019-07-25) but keeps its actual stamp near the end, in
        // milliseconds: 1783363067443, which is `QUOTED_AT` and 443ms. The
        // frame is recognised as quoting for `QUOTED_AT` through that field
        // alone, and only that field moves into the simulated block.
        let venue = address!("28d9ccedf1b7ac9b3f090f4f0292837de87c1d39");
        let mut venues = Venues::default();
        venues.update(venue_of(OTHER_FRAME), Some(QUOTED_AT));
        let (original, stamp) = venues.fold();
        assert_eq!(stamp, Some(QUOTED_AT));
        let (slot, before) = original[&venue]
            .state_diff
            .as_ref()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        let simulated_at = QUOTED_AT - SPACING;
        assert!(Unit::Millis.holds_timestamp(
            &before[MILLIS_STAMP],
            QUOTED_AT,
            simulated_at.into()
        ));

        let restamped = restamp(original.clone(), stamp, simulated_at.into());
        let after = restamped[&venue].state_diff.as_ref().unwrap()[slot];

        // The stamp field now reads the simulated second, in milliseconds...
        assert_eq!(
            after[MILLIS_STAMP],
            (u64::from(simulated_at) * 1000).to_be_bytes()[2..]
        );
        // ...and every byte on either side of it — the maker's price, and the
        // leading bytes that merely look like a timestamp — is untouched.
        assert_eq!(after[..MILLIS_STAMP.start], before[..MILLIS_STAMP.start]);
        assert_eq!(after[MILLIS_STAMP.end..], before[MILLIS_STAMP.end..]);
    }

    #[test]
    fn metric_quote_is_restamped_to_the_simulated_block() {
        // Metric word captured from Titan for block 25,925,280, stamped
        // 1788781715000ms. Simulated at the parent block, 12s earlier, the
        // stamp follows and every other byte stays.
        let original: B256 = "0x5f3f82df171805f5e2f401018738ad0713148735fecc13140001a07bb2de3800"
            .parse()
            .unwrap();
        let expected: B256 = "0x5f3f82df171805f5e2f401018738ad0713148735fecc13140001a07bb2af5800"
            .parse()
            .unwrap();
        // Metric's Pyth reference oracle carries the publish time within the
        // slot (1788781709400ms, 5.6s before `quoted_at`) at bytes 14..20.
        let pyth_original: B256 =
            "0x000000000000000000000000000001a07bb2c858ffff025400000004bf966209"
                .parse()
                .unwrap();
        let pyth_expected: B256 =
            "0x000000000000000000000000000001a07bb2af58ffff025400000004bf966209"
                .parse()
                .unwrap();
        let (quoted_at, simulated_at) = (1_788_781_715u32, 1_788_781_703u64);
        let mut venues = Venues::default();
        venues.update(
            registry_venue(
                Address::ZERO,
                &[(lane(1), original), (lane(2), pyth_original)],
            ),
            Some(quoted_at),
        );
        let (sender, receiver) = watch::channel(non_empty_snapshot(0, Instant::now()));
        publish(&venues, 25_925_280, Some(quoted_at), &sender);
        let handle = handle(receiver, Duration::from_secs(30));

        let overrides = handle.overrides_for(25_925_279, simulated_at).unwrap();
        assert_eq!(lanes_of(&overrides)[&lane(1)], expected);
        assert_eq!(lanes_of(&overrides)[&lane(2)], pyth_expected);

        // Simulated at the block it was quoted for, the word is already right.
        let overrides = handle.overrides_for(25_925_280, quoted_at.into()).unwrap();
        assert_eq!(lanes_of(&overrides)[&lane(1)], original);
        assert_eq!(lanes_of(&overrides)[&lane(2)], pyth_original);
    }

    #[test]
    fn stamp_is_located_by_value_not_by_position() {
        let simulated_at = QUOTED_AT - SPACING;

        // Seconds right-aligned as a uint256.
        let mut word = B256::from([0xab; 32]);
        word[28..].copy_from_slice(&QUOTED_AT.to_be_bytes());
        assert_eq!(
            find_stamps(&word, QUOTED_AT, simulated_at.into()).collect::<Vec<_>>(),
            [(28, Unit::Seconds)]
        );
        restamp_word(&mut word, QUOTED_AT, simulated_at.into());
        assert_eq!(word[28..], simulated_at.to_be_bytes());
        assert_eq!(word[..28], [0xab; 28]);

        // Milliseconds as a uint64, found through its six significant bytes.
        let mut word = B256::from([0xab; 32]);
        word[8..16].copy_from_slice(&(u64::from(QUOTED_AT) * 1000 + 999).to_be_bytes());
        assert_eq!(
            find_stamps(&word, QUOTED_AT, simulated_at.into()).collect::<Vec<_>>(),
            [(10, Unit::Millis)]
        );
        restamp_word(&mut word, QUOTED_AT, simulated_at.into());
        assert_eq!(word[8..16], (u64::from(simulated_at) * 1000).to_be_bytes());
        assert_eq!(word[..8], [0xab; 8]);
        assert_eq!(word[16..], [0xab; 16]);

        // A neighbouring second, in either unit, is not the stamp.
        let mut word = B256::from([0xab; 32]);
        word[..4].copy_from_slice(&(QUOTED_AT - 1).to_be_bytes());
        word[MILLIS_STAMP].copy_from_slice(&((u64::from(QUOTED_AT) + 1) * 1000).to_be_bytes()[2..]);
        assert!(!carries_stamp(&word, QUOTED_AT));

        // In-slot timestamps match down to `simulated_at + 1`, while
        // `simulated_at` itself stays stale regardless of the chain's block
        // time (e.g. 2s), in either unit.
        let short_slot_parent = u64::from(QUOTED_AT - 2);
        let mut word = B256::from([0xab; 32]);
        word[..STAMP_LEN].copy_from_slice(&(QUOTED_AT - 1).to_be_bytes());
        assert_eq!(
            find_stamps(&word, QUOTED_AT, short_slot_parent).collect::<Vec<_>>(),
            [(0, Unit::Seconds)]
        );
        word[..STAMP_LEN].copy_from_slice(&(QUOTED_AT - 2).to_be_bytes());
        assert!(
            find_stamps(&word, QUOTED_AT, short_slot_parent)
                .next()
                .is_none()
        );
        let mut word = B256::from([0xab; 32]);
        word[MILLIS_STAMP].copy_from_slice(&((short_slot_parent + 1) * 1000).to_be_bytes()[2..]);
        assert_eq!(
            find_stamps(&word, QUOTED_AT, short_slot_parent).collect::<Vec<_>>(),
            [(MILLIS_STAMP.start, Unit::Millis)]
        );
        word[MILLIS_STAMP].copy_from_slice(&(short_slot_parent * 1000 + 999).to_be_bytes()[2..]);
        assert!(
            find_stamps(&word, QUOTED_AT, short_slot_parent)
                .next()
                .is_none()
        );
    }

    #[test]
    fn every_copy_of_the_stamp_moves() {
        // A venue keeping its stamp in more than one field only has its quote
        // accepted if all of them move together, so each match is rewritten.
        let simulated_at = QUOTED_AT - SPACING;
        let mut word = B256::from([0xab; 32]);
        word[..4].copy_from_slice(&QUOTED_AT.to_be_bytes());
        word[16..20].copy_from_slice(&QUOTED_AT.to_be_bytes());
        assert_eq!(
            find_stamps(&word, QUOTED_AT, simulated_at.into()).collect::<Vec<_>>(),
            [(0, Unit::Seconds), (16, Unit::Seconds)]
        );

        restamp_word(&mut word, QUOTED_AT, simulated_at.into());
        assert_eq!(word[..4], simulated_at.to_be_bytes());
        assert_eq!(word[16..20], simulated_at.to_be_bytes());
        assert_eq!(word[4..16], [0xab; 12]);
        assert_eq!(word[20..], [0xab; 12]);
    }

    #[test]
    fn venues_sharing_the_registry_keep_each_others_lanes() {
        let venue_a = address!("1111111111111111111111111111111111111111");
        let venue_b = address!("3333333333333333333333333333333333333333");
        let stamp = QUOTED_AT;
        let simulated_at = stamp - 12;

        // Both venues write the *same* registry account, each frame carrying
        // only its own lanes, so overriding the account per frame would drop
        // the other's.
        let handle = handle_for(
            vec![
                registry_venue(venue_a, &[(lane(1), word(stamp, 0xaa))]),
                registry_venue(venue_b, &[(lane(2), word(stamp, 0xbb))]),
            ],
            100,
            Duration::from_secs(30),
        );

        let overrides = handle.overrides_for(99, simulated_at.into()).unwrap();
        let lanes = lanes_of(&overrides);
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[&lane(1)], word(simulated_at, 0xaa));
        assert_eq!(lanes[&lane(2)], word(simulated_at, 0xbb));
    }

    #[tokio::test]
    async fn reconnects_and_serves_newest_frame_from_in_process_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_url: url::Url = format!("ws://{addr}").parse().unwrap();
        let account = address!("2222222222222222222222222222222222222222");
        let first = r#"{"venues":[{"quoteAddress":"0x1111111111111111111111111111111111111111","blockNumber":10,"stateOverride":{"0x2222222222222222222222222222222222222222":{"balance":"0x1"}}}]}"#;
        let second = r#"{"venues":[{"quoteAddress":"0x1111111111111111111111111111111111111111","blockNumber":11,"stateOverride":{"0x2222222222222222222222222222222222222222":{"balance":"0x2"}}}]}"#;

        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut write, _read) = ws.split();
            write.send(Message::Text(first.into())).await.unwrap();
            write.send(Message::Text(second.into())).await.unwrap();
            write.close().await.unwrap();
        });

        let cfg = Config {
            ws_url: server_url,
            max_age: Duration::from_secs(30),
        };
        // Held for the test's lifetime: a dropped sender would leave the stream
        // task reading a closed watcher.
        let (_blocks, blocks) = watch::channel(BlockInfo {
            number: 10,
            timestamp: 1000,
            ..Default::default()
        });
        let handle = spawn_pamm_stream(&cfg, blocks);

        let _ = server_handle.await;

        let got = timeout(Duration::from_secs(2), async {
            loop {
                // The frames name block 11, the block the builder is about to
                // build on top of head 10.
                if let Some(overrides) = handle.overrides_for(10, 1000)
                    && let Some(account_override) = overrides.get(&account)
                    && account_override.balance == Some(U256::from(2))
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(got.is_ok(), "did not observe the newest overrides in time");
    }

    // Real venue quotes captured from the deprecated v1 stream, moved into the
    // `pamm_quote_stream_v2` envelope.
    const FERMI_FRAME: &str = r#"{"venues":[{
        "quoteAddress":"0xb1076fe3ab5e28005c7c323bac5ac06a680d452e",
        "slot":14711587,
        "blockNumber":25475333,
        "timestamp":1783363067584411872,
        "stateOverride":{
            "0xa048e0c08b7acb48363711800ac9d49de8e58d13":{
                "balance":"0x10848dc44f1e140",
                "nonce":"0x42ee"
            },
            "0x14e870f0a7c764ca71289952006d6bf130058927":{
                "balance":"0x10aaf167cb7dbea",
                "nonce":"0x23da"
            },
            "0x69939a6c590c9cd0bf8efbe9b3df2cdac4a4906b":{
                "balance":"0x88ecb0471d376e",
                "nonce":"0x2fad"
            },
            "0xfc42be9494f1af6b03adad71811c62ada2d6f3c3":{
                "balance":"0x10e7e3c0b4f8ba0",
                "nonce":"0x1d99"
            },
            "0xda7afeed01fe625cf15d187a19f94b45f00b8c5f":{
                "balance":"0x0",
                "nonce":"0x1",
                "stateDiff":{
                    "0x6d3af688dd77e4167e6ad8613dea4a162f5e340043b2c026e3d2b5b40d12c92d":"0x6a4bf5fb010000000000000000000000000000000000000000000029cdbee960",
                    "0x9a965d2bccf7f891d58fe85acac20d9de58c11ac1d222dfff7973a09ad71143a":"0x6a4bf5fb010000000000000000000000000000000000000000000029c8581698",
                    "0xe25ff9533ce41163d3738b63c7d954cd7449a0ba0dd0dac8db25ae29536b4961":"0x6a4bf5fb010000000000000000000000000000000000000000000029cdbee960",
                    "0x939ee2e42000f154d3be2302ab4d3cb916e4b2852ef6a0caa2fd76c417120248":"0x6a4bf5fb010000000000000000000000000000000000000000000029c8581698"
                }
            }
        }
    }]}"#;

    const OTHER_FRAME: &str = r#"{"venues":[{
        "quoteAddress":"0x28d9ccedf1b7ac9b3f090f4f0292837de87c1d39",
        "slot":14711587,
        "blockNumber":25475333,
        "timestamp":1783363067506613546,
        "stateOverride":{
            "0x28d9ccedf1b7ac9b3f090f4f0292837de87c1d39":{
                "balance":"0x0",
                "nonce":"0x1",
                "stateDiff":{
                    "0xe3ffa73f3a3b56e693c2ed775464cb3fbe78307b000000000000000000000000":"0x5d393a1348485d39e6f3484885cda948444485cd9644363600019f38b8de3300"
                }
            },
            "0xe3ffa73f3a3b56e693c2ed775464cb3fbe78307b":{
                "balance":"0x12e8705b8c388ab1",
                "nonce":"0xdda1"
            }
        }
    }]}"#;

    #[test]
    fn parses_real_titan_frames() {
        let fermi = venue_of(FERMI_FRAME);
        assert_eq!(fermi.block_number, Some(QUOTED_BLOCK));

        let mut venues = Venues::default();
        venues.update(fermi, Some(QUOTED_AT));
        let (overrides, stamp) = venues.fold();
        assert_eq!(stamp, Some(QUOTED_AT));
        assert_eq!(overrides.len(), 5);

        let entry = &overrides[&REGISTRY];
        assert_eq!(entry.balance, Some(U256::ZERO));
        assert_eq!(entry.nonce, Some(1));
        let diff = entry.state_diff.as_ref().unwrap();
        assert_eq!(diff.len(), 4);
        let slot: B256 = "0x6d3af688dd77e4167e6ad8613dea4a162f5e340043b2c026e3d2b5b40d12c92d"
            .parse()
            .unwrap();
        assert!(diff.contains_key(&slot));
    }

    #[test]
    fn a_lanes_stamp_is_the_timestamp_of_the_block_its_frame_quotes_for() {
        // The whole restamping rule rests on this: the leading bytes of a
        // freshly quoted lane are the timestamp the block being built will
        // have, so which words are stamps is projected from the chain rather
        // than guessed from their contents.
        let projected = quoted_at(&head(), QUOTED_BLOCK, SPACING.into()).unwrap();
        assert_eq!(projected, QUOTED_AT);

        let mut venues = Venues::default();
        venues.update(venue_of(FERMI_FRAME), Some(projected));
        let (overrides, stamp) = venues.fold();
        assert_eq!(stamp, Some(QUOTED_AT));
        let stamp = projected.to_be_bytes();
        assert!(
            lanes_of(&overrides)
                .values()
                .all(|word| word[..STAMP_LEN] == stamp)
        );
    }

    #[test]
    fn block_spacing_is_inferred_from_the_blocks_the_chain_produces() {
        let mut spacing = BlockSpacing::default();
        // Nothing to infer from a single block.
        spacing.observe(&block_after_head(0));
        assert_eq!(spacing.get(), None);

        spacing.observe(&block_after_head(1));
        assert_eq!(spacing.get(), Some(SPACING.into()));

        // A slot nobody proposed widens that one gap, which must not be read as
        // the chain having respaced itself.
        spacing.observe(&block_after_head(3));
        assert_eq!(spacing.get(), Some(SPACING.into()));
    }

    #[test]
    fn a_frame_the_chain_has_already_passed_projects_no_stamp() {
        // The head has moved beyond the block the frame quotes for, so there is
        // no timestamp to project forward to. The snapshot's block gate drops
        // such a frame anyway; this only has to not invent a stamp for it.
        let head = block_after_head(5);
        assert_eq!(quoted_at(&head, QUOTED_BLOCK, SPACING.into()), None);
    }

    #[test]
    fn real_frames_of_different_venues_are_folded_together() {
        let overrides = fold(vec![venue_of(FERMI_FRAME), venue_of(OTHER_FRAME)]);

        assert_eq!(overrides.len(), 7);
        assert!(overrides.contains_key(&REGISTRY));
        assert!(overrides.contains_key(&address!("e3ffa73f3a3b56e693c2ed775464cb3fbe78307b")));
    }

    #[test]
    fn yields_state_overrides_for_real_data() {
        let handle = handle_for(
            vec![venue_of(FERMI_FRAME)],
            25475333,
            Duration::from_secs(30),
        );

        // The frame names 25475333, so it serves a simulation on head 25475332.
        let head_timestamp = u64::from(QUOTED_AT - SPACING);
        let overrides = handle.overrides_for(25475332, head_timestamp).unwrap();
        assert_eq!(overrides.len(), 5);

        // ...but not one on a block the stream has already fallen behind.
        assert!(
            handle
                .overrides_for(25475335, head_timestamp + 36)
                .is_none()
        );
    }

    /// Titan's Fermi router. Its pAMM reverts `StaleUpdate()` unless the
    /// registry word it reads carries the timestamp of the block the call runs
    /// against, which is exactly what restamping provides.
    const FERMI_ROUTER: Address = address!("b1076fe3ab5e28005c7c323bac5ac06a680d452e");
    const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    /// `(address tokenIn, address tokenOut, uint256 amountIn) view` on the
    /// Fermi router. The contract is unverified, so the quote is addressed by
    /// selector rather than by name.
    const QUOTE: [u8; 4] = hex_literal::hex!("300aa47f");

    async fn live_block_watcher(provider: ethrpc::AlloyProvider) -> CurrentBlockWatcher {
        let ws_url: url::Url = std::env::var("NODE_WS_URL").unwrap().parse().unwrap();
        ethrpc::block_stream::current_block_ws_stream(provider, ws_url)
            .await
            .unwrap()
    }

    fn live_stream_config() -> Config {
        Config {
            ws_url: std::env::var("PAMM_QUOTE_STREAM_URL")
                .unwrap()
                .parse()
                .unwrap(),
            max_age: Duration::from_secs(30),
        }
    }

    /// Waits until the stream can project a stamp, which takes one block: the
    /// spacing it needs is inferred from the gap between two heads, so until a
    /// second one lands there is nothing to restamp with and the venue rejects
    /// every lane. Production wears the same warm-up, once per process.
    async fn wait_for_warm_up(blocks: &CurrentBlockWatcher) {
        let mut blocks = blocks.clone();
        timeout(Duration::from_secs(60), blocks.changed())
            .await
            .expect("no block arrived to infer the spacing from")
            .unwrap();
        // The gap is recorded on the first frame after that block, microseconds
        // later at the rate frames arrive.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    /// Quotes 1000 USDT into WETH, returning the amount out.
    async fn quote_amounts(
        provider: &ethrpc::AlloyProvider,
        block: u64,
        overrides: Option<StateOverride>,
    ) -> Result<U256, alloy_transport::TransportError> {
        let args = (USDT, WETH, U256::from(1_000_000_000u64));
        let output = provider
            .call(
                alloy_rpc_types::TransactionRequest::default()
                    .with_to(FERMI_ROUTER)
                    .with_input([QUOTE.as_slice(), &args.abi_encode_params()].concat()),
            )
            .overrides_opt(overrides)
            .block(block.into())
            .await?;
        let (_amount_in, amount_out) = <(U256, U256)>::abi_decode_params(&output).unwrap();
        Ok(amount_out)
    }

    #[tokio::test]
    #[ignore]
    async fn pamm_stelaxis_quotes_in_the_stream_block() {
        sol! {
            function quote(address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256);
        }
        let provider = ethrpc::Web3::new_from_env().provider;
        let blocks = live_block_watcher(provider.clone()).await;
        let stream = spawn_pamm_stream(&live_stream_config(), blocks.clone());
        wait_for_warm_up(&blocks).await;

        let request = alloy_rpc_types::TransactionRequest::default()
            .with_to(address!("77047af6cd8f7f84d96a020a2833d24916b75fde"))
            .with_input(
                quoteCall {
                    tokenIn: address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
                    tokenOut: WETH,
                    amountIn: U256::from(1_000_000_000u64),
                }
                .abi_encode(),
            );

        // Stelaxis does not quote every block. Freeze each sample so both
        // calls see the same maker update even if another frame arrives.
        timeout(Duration::from_secs(90), async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let head = *blocks.borrow();
                let (_, receiver) = watch::channel(stream.0.snapshots.borrow().clone());
                let sample = handle(receiver, stream.0.max_age);
                let Some((state, context)) = sample.quote_overrides(head.number) else {
                    continue;
                };
                let call = provider.call(request.clone()).block(head.number.into());
                let old = sample.overrides_for(head.number, head.timestamp).unwrap();
                let Err(err) = call.clone().overrides(old).await else {
                    continue;
                };
                let revert = err.as_error_resp().and_then(|e| e.as_revert_data());
                if revert != Some(hex_literal::hex!("9c3d724b").into()) {
                    continue;
                }
                if let Ok(output) = call.overrides(state).with_block_overrides(context).await
                    && quoteCall::abi_decode_returns(&output).unwrap() > U256::ZERO
                {
                    return;
                }
            }
        })
        .await
        .expect("no Stelaxis quote succeeded after StaleBook at head");
    }

    /// Exercises the gas path end to end: `Simulator::gas` must estimate a pAMM
    /// call that only succeeds when the live overrides are applied in the
    /// context they were stamped for.
    ///
    /// Also pins down why the estimate is no longer run against `pending`: the
    /// very same overrides are rejected there, because `pending`'s timestamp is
    /// the node's wall clock rather than the block they were stamped for.
    #[tokio::test]
    #[ignore]
    async fn pamm_estimates_gas_for_call() {
        let web3 = ethrpc::Web3::new_from_env();
        let blocks = live_block_watcher(web3.provider.clone()).await;
        let overrides = super::spawn_pamm_stream(&live_stream_config(), blocks.clone());
        wait_for_warm_up(&blocks).await;

        let eth = crate::Ethereum::new(
            web3.clone(),
            chain::Chain::Mainnet,
            Default::default(),
            Arc::new(gas_price_estimation::FakeGasPriceEstimator::default()),
            blocks.clone(),
            U256::from(30_000_000),
        );
        let args = (USDT, WETH, U256::from(1_000_000_000u64));
        let tx = eth_domain_types::Tx {
            from: Address::ZERO,
            to: FERMI_ROUTER,
            value: U256::ZERO.into(),
            input: [QUOTE.as_slice(), &args.abi_encode_params()]
                .concat()
                .into(),
            access_list: Default::default(),
        };

        // Without the stream the venue is stale and the estimate reverts.
        let bare = crate::Simulator::ethereum(eth.clone());
        assert!(
            bare.gas(tx.clone()).await.is_err(),
            "estimate succeeded without overrides, the check proves nothing"
        );

        // With it, the same estimate goes through.
        let mut simulator = crate::Simulator::ethereum(eth);
        simulator.set_simulation_overrides(overrides.clone());
        let gas = simulator
            .gas(tx.clone())
            .await
            .expect("gas estimation reverted with overrides applied");
        assert!(
            gas.0 > U256::from(21_000),
            "implausible gas estimate {gas:?}"
        );

        // ...but not against `pending`, which is where it used to run.
        let head = *blocks.borrow();
        let state = overrides
            .overrides_for(head.number, head.timestamp)
            .expect("stream served no overrides at head");
        let request = alloy_rpc_types::TransactionRequest::default()
            .with_to(FERMI_ROUTER)
            .with_input(tx.input.0.clone());
        assert!(
            web3.provider
                .estimate_gas(request)
                .overrides(state)
                .pending()
                .await
                .is_err(),
            "overrides stamped for {} were accepted at pending",
            head.number
        );
    }

    /// The overrides have to be served continuously, not just in the sliver
    /// right after a block lands. Samples the accessor at chain head across
    /// several blocks and requires virtually all samples to be served; the
    /// block-number gate this replaced scored about 5% here.
    #[tokio::test]
    #[ignore]
    async fn pamm_serves_overrides_across_blocks() {
        let provider = ethrpc::Web3::new_from_env().provider;
        let blocks = live_block_watcher(provider).await;
        let handle = super::spawn_pamm_stream(&live_stream_config(), blocks.clone());
        wait_for_warm_up(&blocks).await;

        // ~60s, several blocks' worth.
        let (mut served, mut withheld) = (0u32, 0u32);
        let mut blocks_seen = std::collections::BTreeSet::new();
        for _ in 0..600 {
            let head = *blocks.borrow();
            blocks_seen.insert(head.number);
            match handle.overrides_for(head.number, head.timestamp) {
                Some(_) => served += 1,
                None => withheld += 1,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert!(
            blocks_seen.len() >= 2,
            "block watcher never advanced, the sample spans no block boundary"
        );
        assert!(
            served >= (served + withheld) * 9 / 10,
            "overrides served for only {served} of {} samples across {} blocks",
            served + withheld,
            blocks_seen.len()
        );
    }

    /// Live conformance check: the overrides this module hands out must
    /// actually make a Titan pAMM quote, in the exact context they are applied
    /// in. Nothing short of a real stream against a real node catches a frame
    /// that describes a different block than the one being simulated.
    #[tokio::test]
    #[ignore]
    async fn pamm_quotes_against_live_stream() {
        let provider = ethrpc::Web3::new_from_env().provider;
        let blocks = live_block_watcher(provider.clone()).await;
        let overrides = super::spawn_pamm_stream(&live_stream_config(), blocks.clone());
        wait_for_warm_up(&blocks).await;

        let quoted = timeout(Duration::from_secs(60), async {
            loop {
                let head = *blocks.borrow();
                if let Some(state) = overrides.overrides_for(head.number, head.timestamp) {
                    // Without the overrides the pool has nothing fresh to
                    // quote from and reverts `StaleUpdate()` (0x666a2814);
                    // with them it quotes the maker's live price.
                    assert!(
                        quote_amounts(&provider, head.number, None).await.is_err(),
                        "venue quoted without overrides, the check proves nothing"
                    );
                    let amount_out = quote_amounts(&provider, head.number, Some(state))
                        .await
                        .expect("pAMM quote reverted with overrides applied");
                    assert!(amount_out > U256::ZERO, "venue quoted nothing");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await;
        assert!(quoted.is_ok(), "stream never served the chain head");
    }
}
