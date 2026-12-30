//! Refund eligibility checks and batch submission.

use {
    crate::{
        infra::{AlloyChain, Postgres},
        submitter::Submitter,
        traits::{ChainRead, ChainWrite, DbRead, RefundSimulation, RefundStatus},
    },
    alloy::primitives::{Address, B256},
    anyhow::Result,
    contracts::CoWSwapEthFlow::EthFlowOrder,
    database::{OrderUid, ethflow_orders::EthOrderPlacement},
    futures::{StreamExt, stream},
    gas_price_estimation::eth_node::NodeGasPriceEstimator,
    std::collections::HashMap,
};

const MAX_NUMBER_OF_UIDS_PER_REFUND_TX: usize = 30;
const BASIS_POINT_DENOMINATOR: f64 = 10_000.0;

type CoWSwapEthFlowAddress = Address;

/// Extracts the EthFlow contract address from an order if it's in the
/// allowlist.
///
/// Returns `None` (with a warning log) if the contract is not enabled for
/// refunds.
fn extract_known_ethflow_address(
    eth_order_placement: &EthOrderPlacement,
    known_ethflow_addresses: &[Address],
) -> Option<Address> {
    let ethflow_contract_address = Address::from_slice(&eth_order_placement.uid.0[32..52]);
    if known_ethflow_addresses.contains(&ethflow_contract_address) {
        Some(ethflow_contract_address)
    } else {
        tracing::warn!(
            uid = const_hex::encode_prefixed(eth_order_placement.uid.0),
            ethflow = ?ethflow_contract_address,
            "refunding orders from specific contract is not enabled",
        );
        None
    }
}

/// Queries on-chain refund status for a single order.
///
/// Returns `None` if the status query fails.
async fn query_order_refund_status<C: ChainRead>(
    chain: &C,
    eth_order_placement: &EthOrderPlacement,
    ethflow_contract_address: Address,
) -> Option<(OrderUid, RefundStatus, Address)> {
    let order_hash: [u8; 32] = eth_order_placement.uid.0[0..32]
        .try_into()
        .expect("order_uid slice with incorrect length");

    let status = match chain
        .get_order_status(ethflow_contract_address, B256::from(order_hash))
        .await
    {
        Err(err) => {
            tracing::error!(
                uid =? B256::from(order_hash),
                ?err,
                "Error while getting the current onchain status of the order"
            );
            return None;
        }
        Ok(other) => other,
    };

    Some((eth_order_placement.uid, status, ethflow_contract_address))
}

/// Filters `refundable_order_uids` by on-chain status, returning only orders
/// that need refund, grouped by EthFlow contract.
///
/// Excludes orders from unknown contracts, failed status queries, already
/// refunded orders, and invalid orders.
async fn identify_uids_refunding_status<C: ChainRead>(
    chain: &C,
    refundable_order_uids: &[EthOrderPlacement],
) -> HashMap<CoWSwapEthFlowAddress, Vec<OrderUid>> {
    let known_ethflow_addresses = chain.ethflow_addresses();

    let futures = refundable_order_uids
        .iter()
        .filter_map(|eth_order_placement| {
            let address =
                extract_known_ethflow_address(eth_order_placement, &known_ethflow_addresses)?;
            Some((eth_order_placement, address))
        })
        .map(|(eth_order_placement, ethflow_contract_address)| {
            query_order_refund_status(chain, eth_order_placement, ethflow_contract_address)
        });

    let uid_with_latest_refundablility = futures::future::join_all(futures).await;
    let mut to_be_refunded_uids = HashMap::<_, Vec<_>>::new();
    let mut invalid_uids = Vec::new();
    for (uid, status, contract_address) in uid_with_latest_refundablility.into_iter().flatten() {
        match status {
            RefundStatus::Refunded => (),
            RefundStatus::Invalid => invalid_uids.push(uid),
            RefundStatus::NotYetRefunded(_) => {
                to_be_refunded_uids
                    .entry(contract_address)
                    .or_default()
                    .push(uid);
            }
        }
    }
    if !invalid_uids.is_empty() {
        // In exceptional cases, e.g. if the refunder tries to refund orders
        // from a previous contract, the order_owners could be zero
        tracing::warn!(
            "Skipping invalid orders (not created in current contract). Uids: {:?}",
            invalid_uids
        );
    }
    to_be_refunded_uids
}

pub struct RefundService<D, CR, CW>
where
    D: DbRead,
    CR: ChainRead,
    CW: ChainWrite,
{
    pub database: D,
    pub chain: CR,
    pub submitter: CW,
    pub min_validity_duration: i64,
    pub min_price_deviation_bps: i64,
}

impl<D, CR, CW> RefundService<D, CR, CW>
where
    D: DbRead,
    CR: ChainRead,
    CW: ChainWrite,
{
    pub fn new(
        database: D,
        chain: CR,
        submitter: CW,
        min_validity_duration: i64,
        min_price_deviation_bps: i64,
    ) -> Self {
        RefundService {
            database,
            chain,
            submitter,
            min_validity_duration,
            min_price_deviation_bps,
        }
    }

    /// Fetches refundable orders from DB, validates on-chain, and submits batch
    /// refunds. Individual failures are logged and skipped.
    pub async fn try_to_refund_all_eligible_orders(&mut self) -> Result<()> {
        let refundable_order_uids = self.get_refundable_ethflow_orders_from_db().await?;

        let to_be_refunded_uids =
            identify_uids_refunding_status(&self.chain, &refundable_order_uids).await;

        self.send_out_refunding_tx(to_be_refunded_uids).await?;
        Ok(())
    }

    /// Fetches expired EthFlow orders that haven't been refunded, invalidated,
    /// or filled.
    pub async fn get_refundable_ethflow_orders_from_db(&self) -> Result<Vec<EthOrderPlacement>> {
        let block_time = self.chain.current_block_timestamp().await? as i64;

        self.database
            .get_refundable_orders(
                block_time,
                self.min_validity_duration,
                self.min_price_deviation_bps as f64 / BASIS_POINT_DENOMINATOR,
            )
            .await
    }

    async fn send_out_refunding_tx(
        &mut self,
        uids_by_contract: HashMap<CoWSwapEthFlowAddress, Vec<OrderUid>>,
    ) -> Result<()> {
        if uids_by_contract.is_empty() {
            return Ok(());
        }

        // For each ethflow contract, issue a separate tx to refund
        for (contract, uids) in uids_by_contract.into_iter() {
            let (uids, encoded_ethflow_orders) = self.select_batch(contract, &uids).await;
            if uids.is_empty() {
                continue;
            }

            tracing::debug!("Trying to refund the following uids: {:?}", uids);

            self.submitter
                .submit_batch(&uids, encoded_ethflow_orders, contract)
                .await?;
        }

        Ok(())
    }

    /// Picks up to `MAX_NUMBER_OF_UIDS_PER_REFUND_TX` orders (to fit into the
    /// gas limit) whose refund succeeds when simulated on its own.
    ///
    /// A single reverting refund reverts the whole batch, so orders failing the
    /// simulation are left out. They don't count towards the limit, so they
    /// can't crowd out refundable orders.
    async fn select_batch(
        &self,
        contract: CoWSwapEthFlowAddress,
        uids: &[OrderUid],
    ) -> (Vec<OrderUid>, Vec<EthFlowOrder::Data>) {
        let (database, chain) = (&self.database, &self.chain);
        stream::iter(uids)
            .map(|uid| async move {
                let order = database
                    .get_ethflow_order_data(uid)
                    .await
                    .inspect_err(|err| tracing::error!(?err, "failed to get data from db"))
                    .ok()?;
                let uid_hex = const_hex::encode_prefixed(uid.0);
                match chain.simulate_refund(contract, &order).await {
                    Ok(RefundSimulation::Succeeds) => Some((*uid, order)),
                    Ok(RefundSimulation::Reverts(reason)) => {
                        tracing::warn!(
                            uid = uid_hex,
                            reason,
                            "skipping order whose refund reverts"
                        );
                        None
                    }
                    Err(err) => {
                        tracing::error!(uid = uid_hex, ?err, "failed to simulate refund");
                        None
                    }
                }
            })
            .buffer_unordered(10)
            .filter_map(futures::future::ready)
            .take(MAX_NUMBER_OF_UIDS_PER_REFUND_TX)
            .unzip()
            .await
    }
}

impl RefundService<Postgres, AlloyChain, Submitter> {
    /// Creates a `RefundService` from its (concrete) components.
    #[allow(clippy::too_many_arguments)]
    pub fn from_components(
        db: sqlx::PgPool,
        web3: ethrpc::Web3,
        ethflow_addresses: Vec<Address>,
        min_validity_duration: i64,
        min_price_deviation_bps: i64,
        signer: alloy::signers::local::PrivateKeySigner,
        max_gas_price: u64,
        start_priority_fee_tip: u64,
        lookback_time: Option<std::time::Duration>,
    ) -> Self {
        // Database layer
        let database = Postgres::new(db, lookback_time);

        // Chain reader
        let chain = AlloyChain::new(web3.provider.clone(), ethflow_addresses, signer.address());

        // Signer/wallet configuration
        let signer_address = signer.address();
        web3.wallet.register_signer(signer);

        // Transaction submitter
        let gas_estimator = Box::new(NodeGasPriceEstimator::new(web3.provider.clone()));
        let submitter = Submitter {
            web3,
            signer_address,
            gas_estimator,
            gas_parameters_of_last_tx: None,
            nonce_of_last_submission: None,
            max_gas_price,
            start_priority_fee_tip,
        };

        Self::new(
            database,
            chain,
            submitter,
            min_validity_duration,
            min_price_deviation_bps,
        )
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::traits::{
            MockChainRead,
            MockChainWrite,
            MockDbRead,
            test::{MockChainReadExt, MockDbReadExt},
        },
        alloy::primitives::{Address, U256, address, b256},
        anyhow::anyhow,
        contracts::CoWSwapEthFlow::EthFlowOrder,
        database::{byte_array::ByteArray, ethflow_orders::EthOrderPlacement},
        rand::random,
        rstest::rstest,
        std::collections::{HashMap, HashSet},
    };

    /// Test addresses with semantic meaning for filtering logic.
    pub const KNOWN_ETHFLOW: Address = Address::repeat_byte(0x11);
    pub const KNOWN_ETHFLOW_2: Address = Address::repeat_byte(0x22);
    pub const EOA_OWNER: Address = Address::repeat_byte(0x44);
    pub const UNKNOWN_ETHFLOW: Address = Address::repeat_byte(0x66);

    /// Asserts the expected number of orders per contract in a grouped result.
    ///
    /// # Panics
    /// Panics if the number of orders for the specified contract does not match
    /// the expected count, or if the set of UID suffixes differs.
    #[track_caller]
    fn assert_orders_by_contract(
        result: &HashMap<CoWSwapEthFlowAddress, Vec<OrderUid>>,
        contract: Address,
        expected_uid_suffixes: &[u8],
    ) {
        // Retrieve the order list for the contract (empty slice if missing)
        let orders = result.get(&contract).map(|v| v.as_slice()).unwrap_or(&[]);

        // Verify the count
        let actual_count = orders.len();
        let expected_count = expected_uid_suffixes.len();
        assert_eq!(
            actual_count, expected_count,
            "Expected {expected_count} orders for contract {contract}, got {actual_count}"
        );

        // Verify the UID suffixes (order‑independent)
        let actual_suffixes: HashSet<u8> = orders.iter().map(|uid| uid.0[31]).collect();
        let expected_suffixes: HashSet<u8> = expected_uid_suffixes.iter().copied().collect();

        assert_eq!(
            actual_suffixes, expected_suffixes,
            "Order uid_suffixes mismatch for contract {contract}"
        );
    }

    /// Builds an `EthOrderPlacement` with the given contract address embedded
    /// in the UID.
    ///
    /// # UID Structure (56 bytes total)
    ///
    /// The CoW Protocol Order UID has the following layout:
    /// - Bytes 0-31: Order hash (keccak256 of order data)
    /// - Bytes 32-51: Contract address (EthFlow contract that created the
    ///   order)
    /// - Bytes 52-55: Valid-to timestamp (big-endian u32)
    ///
    /// This function creates a test UID where:
    /// - `uid_suffix` is placed at byte 31 (end of order hash) for easy
    ///   identification
    /// - `contract_addr` occupies bytes 32-52 to simulate the EthFlow contract
    ///   address
    ///
    /// # Arguments
    /// - `uid_suffix`: A byte value placed at position 31 to distinguish test
    ///   orders
    /// - `contract_addr`: The EthFlow contract address to embed in bytes 32-52
    fn create_test_order_placement(uid_suffix: u8, contract_addr: Address) -> EthOrderPlacement {
        let mut uid_bytes = [0u8; 56];
        uid_bytes[31] = uid_suffix;
        uid_bytes[32..52].copy_from_slice(contract_addr.as_slice());
        EthOrderPlacement {
            uid: ByteArray(uid_bytes),
            valid_to: 1000,
        }
    }

    /// Order data carrying the UID suffix in `validTo`, so that mocks receiving
    /// only the order data can tell orders apart.
    fn order_data_tagged_with_uid(uid: &OrderUid) -> EthFlowOrder::Data {
        EthFlowOrder::Data {
            validTo: uid.0[31].into(),
            ..Default::default()
        }
    }

    /// Asserts that every UID is submitted together with its own order data,
    /// as tagged by [`order_data_tagged_with_uid`].
    #[track_caller]
    fn assert_uids_match_orders(uids: &[OrderUid], orders: &[EthFlowOrder::Data]) {
        let uid_tags: Vec<u32> = uids.iter().map(|uid| uid.0[31].into()).collect();
        let order_tags: Vec<u32> = orders.iter().map(|order| order.validTo).collect();
        assert_eq!(uid_tags, order_tags, "UIDs and order data don't line up");
    }

    /// The UID suffixes in ascending order, since batches come out in no
    /// particular order.
    fn sorted_suffixes(uids: &[OrderUid]) -> Vec<u8> {
        let mut suffixes: Vec<_> = uids.iter().map(|uid| uid.0[31]).collect();
        suffixes.sort();
        suffixes
    }

    // Tests

    /// Orders whose refund simulation fails are left out of the batch.
    #[tokio::test]
    async fn test_send_out_refunding_tx_skips_failed_simulations() {
        let mut mock_db = MockDbRead::new();
        mock_db
            .expect_get_ethflow_order_data()
            .returning(|uid| Ok(order_data_tagged_with_uid(uid)));

        let mut mock_chain = MockChainRead::new();
        // The refund of order 2 reverts and the simulation of order 4 fails
        mock_chain
            .expect_simulate_refund()
            .withf(|contract, _| *contract == KNOWN_ETHFLOW)
            .returning(|_, order| match order.validTo {
                2 => Ok(RefundSimulation::Reverts("EthTransferFailed".into())),
                4 => Err(anyhow!("RPC timeout")),
                _ => Ok(RefundSimulation::Succeeds),
            });

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(|uids, orders, contract| {
                assert_eq!(sorted_suffixes(uids), [1, 3]);
                assert_uids_match_orders(uids, &orders);
                assert_eq!(contract, KNOWN_ETHFLOW);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let uids = (1..=4)
            .map(|i| create_test_order_placement(i, KNOWN_ETHFLOW).uid)
            .collect();
        service
            .send_out_refunding_tx(HashMap::from([(KNOWN_ETHFLOW, uids)]))
            .await
            .unwrap();
    }

    /// Orders failing the refund simulation don't take up slots in the batch,
    /// so they can't crowd out refundable orders.
    #[tokio::test]
    async fn test_send_out_refunding_tx_failed_simulations_do_not_count_towards_cap() {
        const FAILING: u8 = 10;
        // Exactly enough refundable orders to fill the batch
        const INPUT_COUNT: u8 = FAILING + MAX_NUMBER_OF_UIDS_PER_REFUND_TX as u8;

        let mut mock_db = MockDbRead::new();
        mock_db
            .expect_get_ethflow_order_data()
            .returning(|uid| Ok(order_data_tagged_with_uid(uid)));

        let mut mock_chain = MockChainRead::new();
        mock_chain.expect_simulate_refund().returning(|_, order| {
            if order.validTo < u32::from(FAILING) {
                return Ok(RefundSimulation::Reverts("EthTransferFailed".into()));
            }
            Ok(RefundSimulation::Succeeds)
        });

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(|uids, orders, _| {
                let refundable: Vec<_> = (FAILING..INPUT_COUNT).collect();
                assert_eq!(sorted_suffixes(uids), refundable);
                assert_uids_match_orders(uids, &orders);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let uids = (0..INPUT_COUNT)
            .map(|i| create_test_order_placement(i, KNOWN_ETHFLOW).uid)
            .collect();
        service
            .send_out_refunding_tx(HashMap::from([(KNOWN_ETHFLOW, uids)]))
            .await
            .unwrap();
    }

    /// No transaction is sent when no refund simulation succeeds.
    #[rstest]
    #[case::refunds_revert(true)]
    #[case::simulations_fail(false)]
    #[tokio::test]
    async fn test_send_out_refunding_tx_all_simulations_fail_skips_submission(
        #[case] refunds_revert: bool,
    ) {
        let mut mock_db = MockDbRead::new();
        mock_db.with_default_ethflow_order_data();

        let mut mock_chain = MockChainRead::new();
        mock_chain.expect_simulate_refund().returning(move |_, _| {
            if refunds_revert {
                return Ok(RefundSimulation::Reverts("EthTransferFailed".into()));
            }
            Err(anyhow!("RPC timeout"))
        });

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter.expect_submit_batch().never();

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let uids = (1..=2)
            .map(|i| create_test_order_placement(i, KNOWN_ETHFLOW).uid)
            .collect();
        service
            .send_out_refunding_tx(HashMap::from([(KNOWN_ETHFLOW, uids)]))
            .await
            .unwrap();
    }

    /// Orders from unknown EthFlow contracts are filtered out.
    #[rstest]
    #[case::known_contract_included(KNOWN_ETHFLOW, true)]
    #[case::unknown_contract_filtered(UNKNOWN_ETHFLOW, false)]
    #[tokio::test]
    async fn test_ethflow_contract_filtering(#[case] contract: Address, #[case] included: bool) {
        let mut mock_chain = MockChainRead::new();
        mock_chain
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW])
            .with_order_status(RefundStatus::NotYetRefunded(EOA_OWNER));

        let order = create_test_order_placement(1, contract);
        let uid = order.uid;
        let result = identify_uids_refunding_status(&mock_chain, &[order]).await;

        let expected = HashMap::from_iter(included.then(|| (contract, vec![uid])));
        assert_eq!(result, expected);
    }

    /// Orders with non-refundable status or status query errors are excluded.
    #[rstest]
    #[case::already_refunded(Some(RefundStatus::Refunded))]
    #[case::invalid_order(Some(RefundStatus::Invalid))]
    #[case::status_query_error(None)]
    #[tokio::test]
    async fn test_non_refundable_status_excludes_order(#[case] status: Option<RefundStatus>) {
        let mut mock_chain = MockChainRead::new();

        // Allow the order through the allowlist check
        mock_chain.with_ethflow_addresses(vec![KNOWN_ETHFLOW]);

        // Return the parameterized status (Refunded, Invalid, or Error) to
        // verify that orders with non-refundable statuses are excluded
        // from the result
        mock_chain
            .expect_get_order_status()
            .returning(move |_, _| status.ok_or(anyhow!("RPC error")));

        let order = create_test_order_placement(1, KNOWN_ETHFLOW);
        let result = identify_uids_refunding_status(&mock_chain, &[order]).await;

        assert!(result.is_empty());
    }

    /// When all orders are already refunded on-chain, the result is empty.
    ///
    /// This verifies the edge case where no orders need refund, which should
    /// result in an empty map (and thus no submission).
    #[tokio::test]
    async fn test_all_orders_already_refunded() {
        let mut mock_chain = MockChainRead::new();
        mock_chain
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW])
            .with_order_status(RefundStatus::Refunded);

        let orders: Vec<_> = (1..=5)
            .map(|i| create_test_order_placement(i, KNOWN_ETHFLOW))
            .collect();

        let result = identify_uids_refunding_status(&mock_chain, &orders).await;

        assert!(
            result.is_empty(),
            "All orders were refunded; result should be empty"
        );
    }

    /// A single order is forwarded to the submitter with correct arguments.
    #[tokio::test]
    async fn test_send_out_refunding_tx_calls_submitter() {
        let order = create_test_order_placement(1, KNOWN_ETHFLOW);
        let uid = order.uid;

        let mut mock_db = MockDbRead::new();
        mock_db
            .expect_get_ethflow_order_data()
            .returning(|uid| Ok(order_data_tagged_with_uid(uid)));

        let mut mock_chain = MockChainRead::new();
        mock_chain.refund_simulation_succeeds();

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(move |uids, orders, contract| {
                assert_eq!(uids, [uid]);
                assert_uids_match_orders(uids, &orders);
                assert_eq!(contract, KNOWN_ETHFLOW);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let mut uids_by_contract = HashMap::new();
        uids_by_contract.insert(KNOWN_ETHFLOW, vec![uid]);

        service
            .send_out_refunding_tx(uids_by_contract)
            .await
            .unwrap();
    }

    /// Empty order map does not trigger any submission.
    #[tokio::test]
    async fn test_send_out_refunding_tx_empty_map_skips_submission() {
        // No expectations needed for DB or chain because empty input
        // short-circuits before any DB and chain calls
        let mock_db = MockDbRead::new();
        let mock_chain = MockChainRead::new();

        // Submitter has no expectations: test will fail if submit is called,
        // verifying that empty input correctly skips submission
        let mock_submitter = MockChainWrite::new();

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let result = service.send_out_refunding_tx(HashMap::new()).await;
        assert!(result.is_ok());
    }

    /// Orders are capped at `MAX_NUMBER_OF_UIDS_PER_REFUND_TX` per contract.
    #[rstest]
    #[case::below_max_no_truncation(29, 29)]
    #[case::at_max_no_truncation(
        MAX_NUMBER_OF_UIDS_PER_REFUND_TX,
        MAX_NUMBER_OF_UIDS_PER_REFUND_TX
    )]
    #[case::one_above_max_truncates(31, MAX_NUMBER_OF_UIDS_PER_REFUND_TX)]
    #[case::above_max_truncates(35, MAX_NUMBER_OF_UIDS_PER_REFUND_TX)]
    #[case::double_max_truncates(60, MAX_NUMBER_OF_UIDS_PER_REFUND_TX)]
    #[tokio::test]
    async fn test_send_out_refunding_tx_order_count_boundary(
        #[case] input_count: usize,
        #[case] expected_count: usize,
    ) {
        let mut mock_db = MockDbRead::new();
        mock_db.with_default_ethflow_order_data();

        let mut mock_chain = MockChainRead::new();
        mock_chain.refund_simulation_succeeds();

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(move |uids, orders, _| {
                assert_eq!(uids.len(), expected_count);
                assert_eq!(orders.len(), expected_count);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let mut uids_by_contract = HashMap::new();
        let uids = (0..input_count as u8)
            .map(|i| create_test_order_placement(i, KNOWN_ETHFLOW).uid)
            .collect();
        uids_by_contract.insert(KNOWN_ETHFLOW, uids);

        service
            .send_out_refunding_tx(uids_by_contract)
            .await
            .unwrap();
    }

    /// Orders from multiple contracts trigger separate submissions.
    #[tokio::test]
    async fn test_send_out_refunding_tx_multiple_contracts() {
        let uid1 = create_test_order_placement(1, KNOWN_ETHFLOW).uid;
        let uid2 = create_test_order_placement(2, KNOWN_ETHFLOW_2).uid;

        let mut mock_db = MockDbRead::new();
        mock_db.with_default_ethflow_order_data();

        let mut mock_chain = MockChainRead::new();
        mock_chain.refund_simulation_succeeds();

        // Each contract gets its own refund transaction with only its orders
        let mut mock_submitter = MockChainWrite::new();
        for (contract, uid) in [(KNOWN_ETHFLOW, uid1), (KNOWN_ETHFLOW_2, uid2)] {
            mock_submitter
                .expect_submit_batch()
                .times(1)
                .withf(move |_, _, submitted_to| *submitted_to == contract)
                .returning(move |uids, _, _| {
                    assert_eq!(uids, [uid]);
                    Ok(())
                });
        }

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let mut uids_by_contract = HashMap::new();
        uids_by_contract.insert(KNOWN_ETHFLOW, vec![uid1]);
        uids_by_contract.insert(KNOWN_ETHFLOW_2, vec![uid2]);

        service
            .send_out_refunding_tx(uids_by_contract)
            .await
            .unwrap();
    }

    /// DB errors for individual orders are skipped; other orders proceed.
    #[tokio::test]
    async fn test_send_out_refunding_tx_db_error_skips_order() {
        let uid1 = create_test_order_placement(1, KNOWN_ETHFLOW).uid;
        let uid2 = create_test_order_placement(2, KNOWN_ETHFLOW).uid;

        let mut mock_db = MockDbRead::new();

        // First order (uid_suffix=1) fails DB lookup to test error handling
        mock_db
            .expect_get_ethflow_order_data()
            .withf(|uid| uid.0[31] == 1)
            .returning(|_| Err(anyhow!("DB error")));

        // Second order (uid_suffix=2) succeeds to verify partial success
        // behavior
        mock_db
            .expect_get_ethflow_order_data()
            .withf(|uid| uid.0[31] == 2)
            .returning(|uid| Ok(order_data_tagged_with_uid(uid)));

        let mut mock_chain = MockChainRead::new();
        mock_chain.refund_simulation_succeeds();

        let mut mock_submitter = MockChainWrite::new();

        // Only the order whose data could be read is submitted
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(move |uids, orders, _| {
                assert_eq!(uids, [uid2]);
                assert_uids_match_orders(uids, &orders);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let mut uids_by_contract = HashMap::new();
        uids_by_contract.insert(KNOWN_ETHFLOW, vec![uid1, uid2]);

        service
            .send_out_refunding_tx(uids_by_contract)
            .await
            .unwrap();
    }

    /// No transaction is sent when every DB lookup fails.
    #[tokio::test]
    async fn test_send_out_refunding_tx_all_db_calls_fail_skips_submission() {
        let uid1 = create_test_order_placement(1, KNOWN_ETHFLOW).uid;
        let uid2 = create_test_order_placement(2, KNOWN_ETHFLOW).uid;

        let mut mock_db = MockDbRead::new();

        // All DB lookups fail to test edge case where no order data is
        // available
        mock_db
            .expect_get_ethflow_order_data()
            .returning(|_| Err(anyhow!("DB connection lost")));

        let mock_chain = MockChainRead::new();

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter.expect_submit_batch().never();

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let mut uids_by_contract = HashMap::new();
        uids_by_contract.insert(KNOWN_ETHFLOW, vec![uid1, uid2]);

        service
            .send_out_refunding_tx(uids_by_contract)
            .await
            .unwrap();
    }

    /// Submitter error on first contract short-circuits; remaining contracts
    /// are not attempted.
    ///
    /// NOTE: HashMap iteration order is non-deterministic, so we cannot predict
    /// which contract will be processed first. This test verifies that:
    /// 1. The error propagates (result is Err)
    /// 2. Only one submission is attempted (times(1))
    ///
    /// The test remains valid regardless of iteration order because both
    /// contracts would fail with the same error.
    #[tokio::test]
    async fn test_send_out_refunding_tx_error_short_circuits() {
        let mut mock_db = MockDbRead::new();
        // Return order data successfully; the error will come from submission
        mock_db.with_default_ethflow_order_data();

        let mut mock_chain = MockChainRead::new();
        mock_chain.refund_simulation_succeeds();

        let mut mock_submitter = MockChainWrite::new();

        // Fail on first submission to verify error propagation stops processing
        // Due to HashMap's non-deterministic iteration order, we cannot predict
        // which contract will be attempted first, but we know only one will be
        // tried
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(|_, _, _| Err(anyhow!("Submission failed")));

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let uid1 = create_test_order_placement(1, KNOWN_ETHFLOW).uid;
        let uid2 = create_test_order_placement(2, KNOWN_ETHFLOW_2).uid;
        let mut uids_by_contract = HashMap::new();
        uids_by_contract.insert(KNOWN_ETHFLOW, vec![uid1]);
        uids_by_contract.insert(KNOWN_ETHFLOW_2, vec![uid2]);

        let result = service.send_out_refunding_tx(uids_by_contract).await;
        assert!(result.is_err());
    }

    /// An eligible order is fetched, validated, and submitted for refund.
    #[tokio::test]
    async fn test_try_to_refund_happy_path() {
        let mut mock_db = MockDbRead::new();
        let order = create_test_order_placement(1, KNOWN_ETHFLOW);
        let uid = order.uid;
        mock_db.with_refundable_orders(vec![order]);

        mock_db.with_default_ethflow_order_data();

        let mut mock_chain = MockChainRead::new();
        mock_chain
            .with_block_timestamp(1000)
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW])
            .with_order_status(RefundStatus::NotYetRefunded(EOA_OWNER))
            .refund_simulation_succeeds();

        let mut mock_submitter = MockChainWrite::new();
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(move |uids, _, contract| {
                assert_eq!(uids, [uid]);
                assert_eq!(contract, KNOWN_ETHFLOW);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        service.try_to_refund_all_eligible_orders().await.unwrap();
    }

    /// Empty database result does not trigger any submission.
    #[tokio::test]
    async fn test_try_to_refund_empty_db_result() {
        let mut mock_db = MockDbRead::new();
        mock_db.with_refundable_orders(vec![]);

        let mut mock_chain = MockChainRead::new();
        mock_chain
            .with_block_timestamp(1000)
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW]);

        // Submitter has no expectations: test fails if submit is called
        let mock_submitter = MockChainWrite::new();

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        let result = service.try_to_refund_all_eligible_orders().await;
        assert!(result.is_ok());
    }

    /// When some orders are already refunded on-chain, only pending orders are
    /// submitted.
    #[tokio::test]
    async fn test_try_to_refund_mixed_orders() {
        let order_valid = create_test_order_placement(1, KNOWN_ETHFLOW);
        let order_refunded = create_test_order_placement(2, KNOWN_ETHFLOW);
        let uid_valid = order_valid.uid;

        let mut mock_db = MockDbRead::new();

        // Return two orders from DB: one still needs refund, one already
        // refunded on-chain
        mock_db.with_refundable_orders(vec![order_valid, order_refunded]);

        // Return order data for the order that passes on-chain validation
        mock_db.with_default_ethflow_order_data();

        let mut mock_chain = MockChainRead::new();

        // Block timestamp and known contracts for DB query
        mock_chain
            .with_block_timestamp(1000)
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW])
            .refund_simulation_succeeds();

        // Order 1 (uid_suffix=1) is eligible for refund
        mock_chain
            .expect_get_order_status()
            .withf(|_, order_hash| order_hash.0[31] == 1)
            .returning(|_, _| Ok(RefundStatus::NotYetRefunded(EOA_OWNER)));

        // Order 2 (uid_suffix=2) was already refunded on-chain, should be
        // filtered out
        mock_chain
            .expect_get_order_status()
            .withf(|_, order_hash| order_hash.0[31] == 2)
            .returning(|_, _| Ok(RefundStatus::Refunded));

        let mut mock_submitter = MockChainWrite::new();

        // Only order 1 is submitted (order 2 is filtered out as already
        // refunded)
        mock_submitter
            .expect_submit_batch()
            .times(1)
            .returning(move |uids, _, _| {
                assert_eq!(uids, [uid_valid]);
                Ok(())
            });

        let mut service = RefundService::new(mock_db, mock_chain, mock_submitter, 3600, 100);

        service.try_to_refund_all_eligible_orders().await.unwrap();
    }

    /// Orders are grouped by their originating EthFlow contract.
    #[tokio::test]
    async fn test_identify_groups_orders_by_contract() {
        let order1 = create_test_order_placement(1, KNOWN_ETHFLOW);
        let order2 = create_test_order_placement(2, KNOWN_ETHFLOW);
        let order3 = create_test_order_placement(3, KNOWN_ETHFLOW_2);

        let mut mock_chain = MockChainRead::new();
        mock_chain
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW, KNOWN_ETHFLOW_2])
            .with_order_status(RefundStatus::NotYetRefunded(EOA_OWNER));

        let result = identify_uids_refunding_status(&mock_chain, &[order1, order2, order3]).await;

        assert_eq!(result.len(), 2);
        assert_orders_by_contract(&result, KNOWN_ETHFLOW, &[1, 2]);
        assert_orders_by_contract(&result, KNOWN_ETHFLOW_2, &[3]);
    }

    /// Empty input returns empty result.
    #[tokio::test]
    async fn test_identify_empty_input() {
        let mut mock_chain = MockChainRead::new();
        mock_chain.with_ethflow_addresses(vec![KNOWN_ETHFLOW]);

        let result = identify_uids_refunding_status(&mock_chain, &[]).await;

        assert!(result.is_empty());
    }

    /// Verifies that the order hash is correctly extracted from UID bytes
    /// [0..32].
    ///
    /// The refund service extracts the order hash from the first 32 bytes of
    /// the UID to query on-chain status.
    #[tokio::test]
    async fn test_order_hash_extraction_from_uid() {
        let expected_hash: [u8; 32] = random();

        let mut mock_chain = MockChainRead::new();
        mock_chain.with_ethflow_addresses(vec![KNOWN_ETHFLOW]);

        mock_chain
            .expect_get_order_status()
            .times(1)
            .returning(move |_, order_hash| {
                assert_eq!(order_hash, B256::from(expected_hash));
                Ok(RefundStatus::NotYetRefunded(EOA_OWNER))
            });

        // Build a UID with the expected hash in bytes [0..32]
        let mut uid_bytes = [0u8; 56];
        uid_bytes[0..32].copy_from_slice(&expected_hash);
        uid_bytes[32..52].copy_from_slice(KNOWN_ETHFLOW.as_slice());

        let order = EthOrderPlacement {
            uid: ByteArray(uid_bytes),
            valid_to: 1000,
        };

        identify_uids_refunding_status(&mock_chain, &[order]).await;
    }

    /// Verifies that the contract address is correctly extracted from UID bytes
    /// [32..52].
    ///
    /// The refund service extracts the EthFlow contract address from bytes
    /// 32-52 to determine which contract the order belongs to. This test
    /// ensures the extraction produces the correct Address value.
    #[rstest]
    #[case::known_ethflow(KNOWN_ETHFLOW)]
    #[case::known_ethflow_2(KNOWN_ETHFLOW_2)]
    #[case::all_zeros(Address::ZERO)]
    #[case::all_ones(Address::repeat_byte(0xFF))]
    #[tokio::test]
    async fn test_contract_address_extraction_from_uid(#[case] contract: Address) {
        let mut mock_chain = MockChainRead::new();

        // Only allow the specific contract being tested
        mock_chain
            .with_ethflow_addresses(vec![contract])
            .with_order_status(RefundStatus::NotYetRefunded(EOA_OWNER));

        // Build a UID with the contract address in bytes [32..52]
        let mut uid_bytes = [0u8; 56];
        uid_bytes[31] = 1; // uid_suffix for identification
        uid_bytes[32..52].copy_from_slice(contract.as_slice());

        let order = EthOrderPlacement {
            uid: ByteArray(uid_bytes),
            valid_to: 1000,
        };

        let result = identify_uids_refunding_status(&mock_chain, &[order]).await;

        // The order should be grouped under the correct contract
        assert_orders_by_contract(&result, contract, &[1]);
    }

    /// When multiple status queries fail, all failed orders are excluded.
    #[tokio::test]
    async fn test_multiple_status_query_failures() {
        // Orders 1 and 2 fail with RPC errors to test partial failure handling
        // Order 3 succeeds to verify successful orders are still processed
        let order1 = create_test_order_placement(1, KNOWN_ETHFLOW);
        let order2 = create_test_order_placement(2, KNOWN_ETHFLOW);
        let order3 = create_test_order_placement(3, KNOWN_ETHFLOW);

        let mut mock_chain = MockChainRead::new();

        // All orders pass the allowlist check
        mock_chain
            .with_ethflow_addresses(vec![KNOWN_ETHFLOW])
            .expect_get_order_status()
            .returning(|_, order_hash| match order_hash.0[31] {
                1 | 2 => Err(anyhow!("RPC timeout")),
                3 => Ok(RefundStatus::NotYetRefunded(EOA_OWNER)),
                _ => unreachable!(),
            });

        let result = identify_uids_refunding_status(&mock_chain, &[order1, order2, order3]).await;

        // Only order 3 should be included (orders 1 and 2 failed status check)
        assert_orders_by_contract(&result, KNOWN_ETHFLOW, &[3]);
    }

    /// Refund simulation catches a real Sepolia order that can't be refunded:
    /// its owner is an EIP-7702 delegated account whose code rejects ETH, so
    /// the refund reverts with `EthTransferFailed`.
    #[tokio::test]
    #[ignore] // Run with: cargo nextest run -p refunder test_problematic_sepolia_order --run-ignored ignored-only
    async fn test_problematic_sepolia_order() {
        const ETHFLOW: Address = address!("ba3cb449bd2b4adddbc894d8697f5170800eadec");

        let (provider, _wallet) = ethrpc::alloy::provider(
            "https://ethereum-sepolia-rpc.publicnode.com",
            ethrpc::Config::default(),
            None,
        );
        // Anyone may refund an expired order, so any sender works
        let chain = AlloyChain::new(provider, vec![ETHFLOW], Address::repeat_byte(0x01));

        let order = EthFlowOrder::Data {
            buyToken: address!("be72e441bf55620febc26715db68d3494213d8cb"),
            receiver: address!("66c9152339ce05ee0c8a8eff9eef8230abfe8350"),
            sellAmount: U256::from(1_000_000_000_000_000_u64),
            buyAmount: U256::from(388_998_458_800_911_535_u64),
            appData: b256!("6993545f3ae767acb0766470c28fe753b072f22d18f02099aa2e1ce06708bcfa"),
            feeAmount: U256::ZERO,
            validTo: 1_751_857_174,
            partiallyFillable: false,
            quoteId: 0,
        };

        let simulation = chain.simulate_refund(ETHFLOW, &order).await.unwrap();
        assert!(
            matches!(&simulation, RefundSimulation::Reverts(reason) if reason.contains("EthTransferFailed")),
            "{simulation:?}"
        );
    }
}
