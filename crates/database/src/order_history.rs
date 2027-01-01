use {
    crate::{Address, jit_orders, orders},
    futures::stream::BoxStream,
    sqlx::PgConnection,
    tracing::instrument,
};

#[instrument(skip_all)]
pub fn user_orders<'a>(
    ex: &'a mut PgConnection,
    owner: &'a Address,
    offset: i64,
    limit: Option<i64>,
) -> BoxStream<'a, Result<orders::FullOrder, sqlx::Error>> {
    // As a future consideration for this query we could move from offset to an
    // approach called keyset pagination where the offset is identified by "key"
    // of the previous query. In our case that would be the lowest
    // creation_timestamp. This way the database can start immediately at the
    // offset through the index without enumerating the first N elements
    // before as is the case with OFFSET.
    // On the other hand that approach is less flexible so we will consider if
    // we see that these queries are taking too long in practice.
    #[rustfmt::skip]
    const QUERY: &str = const_format::concatcp!(
        // Phase 1: find the page of UIDs using cheap index scans.
        // Because we `UNION` the sub-query results before determining the
        // window requested by the user, each sub-query must provide up to
        // LIMIT + OFFSET distinct orders in the same order.
        "WITH page_uids AS (",
            " SELECT uid, creation_timestamp, block_number, log_index FROM (",
                // regular orders with that owner (relies on the
                // `user_order_creation_timestamp` index)
                " (",
                "  SELECT o.uid, o.creation_timestamp, NULL::bigint AS block_number, NULL::bigint AS log_index",
                "  FROM orders o",
                "  WHERE o.owner = $1",
                "  ORDER BY creation_timestamp DESC, uid DESC",
                "  LIMIT $2 + $3",
                " )",
                " UNION ALL",
                // onchain placed orders from that sender - gets a dedicated
                // subquery to avoid having to needlessly LEFT JOIN potentially
                // thousands of onchain_placed_orders on orders because those
                // are relatively rare
                //
                // relies on the `order_sender` index
                " (",
                "  SELECT o.uid, o.creation_timestamp, NULL::bigint AS block_number, NULL::bigint AS log_index",
                "  FROM onchain_placed_orders opo",
                "  JOIN orders o ON opo.uid = o.uid",
                "  WHERE opo.sender = $1 AND o.owner != $1",
                "  ORDER BY creation_timestamp DESC, uid DESC",
                "  LIMIT $2 + $3",
                " )",
                " UNION ALL",
                // A JIT UID can have several historical observations. Keep
                // the oldest observation before applying the branch limit so
                // repeated UIDs cannot displace distinct orders. Normal orders
                // take precedence over JIT observations of the same UID.
                //
                // Keep the checks scalar so Postgres can stop the timestamp
                // index scan at the branch limit instead of joining whole tables.
                " (",
                "  SELECT j.uid, j.creation_timestamp, j.block_number, j.log_index",
                "  FROM jit_orders j",
                "  WHERE j.owner = $1",
                "    AND (SELECT 1 FROM orders o WHERE o.uid = j.uid) IS NULL",
                "    AND (",
                "      SELECT 1 FROM jit_orders earlier WHERE earlier.uid = j.uid",
                "      AND (earlier.creation_timestamp, earlier.block_number, earlier.log_index)",
                "        < (j.creation_timestamp, j.block_number, j.log_index)",
                "      LIMIT 1",
                "    ) IS NULL",
                "  ORDER BY j.creation_timestamp DESC, j.uid DESC",
                "  LIMIT $2 + $3",
                " )",
            " ) combined",
            " ORDER BY creation_timestamp DESC, uid DESC",
            " LIMIT $2 OFFSET $3",
        ") ",
        // Phase 2: fetch full rows for the relevant UIDs only
        " (",
        "  SELECT ", orders::SELECT,
        "  FROM ", orders::FROM,
        "  WHERE o.uid IN (SELECT uid FROM page_uids WHERE block_number IS NULL)",
        " )",
        " UNION ALL",
        " (",
        "  SELECT ", jit_orders::SELECT,
        "  FROM ", jit_orders::FROM,
        "  WHERE (o.block_number, o.log_index) IN (SELECT block_number, log_index FROM page_uids)",
        " )",
        " ORDER BY creation_timestamp DESC, uid DESC",
    );
    sqlx::query_as(QUERY)
        .bind(owner)
        .bind(limit)
        .bind(offset)
        .fetch(ex)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            byte_array::ByteArray,
            events::{Event, EventIndex, Settlement, Trade},
            onchain_broadcasted_orders::{OnchainOrderPlacement, insert_onchain_order},
        },
        chrono::{DateTime, Duration, Utc},
        futures::StreamExt,
        sqlx::{Connection, types::BigDecimal},
    };

    type Data = ([u8; 56], Address, DateTime<Utc>);
    async fn user_orders(
        ex: &mut PgConnection,
        owner: &Address,
        offset: i64,
        limit: Option<i64>,
    ) -> Vec<Data> {
        super::user_orders(ex, owner, offset, limit)
            .map(|o| {
                let o = o.unwrap();
                (o.uid.0, o.owner, o.creation_timestamp)
            })
            .collect::<Vec<_>>()
            .await
    }

    fn history_uid(owner: Address, key: u8) -> ByteArray<56> {
        let mut uid = [key; 56];
        uid[32..52].copy_from_slice(&owner.0);
        ByteArray(uid)
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_user_orders_paginates_repeated_jit_observations() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let owner = ByteArray([1u8; 20]);
        let newer = history_uid(owner, 0xaa);
        let older = history_uid(owner, 0xbb);
        let now = DateTime::from_timestamp(1_000_000, 0).unwrap();
        let earlier = now - Duration::seconds(1);
        jit_orders::insert(
            &mut db,
            &[
                jit_orders::JitOrder {
                    uid: newer,
                    owner,
                    creation_timestamp: now,
                    block_number: 2,
                    ..Default::default()
                },
                jit_orders::JitOrder {
                    uid: newer,
                    owner,
                    creation_timestamp: now,
                    block_number: 3,
                    ..Default::default()
                },
                jit_orders::JitOrder {
                    uid: older,
                    owner,
                    creation_timestamp: earlier,
                    block_number: 1,
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();

        assert_eq!(
            user_orders(&mut db, &owner, 0, Some(1)).await,
            vec![(newer.0, owner, now)]
        );
        assert_eq!(
            user_orders(&mut db, &owner, 1, Some(1)).await,
            vec![(older.0, owner, earlier)]
        );
        assert_eq!(
            user_orders(&mut db, &owner, 0, Some(2)).await,
            vec![(newer.0, owner, now), (older.0, owner, earlier)]
        );
        assert!(user_orders(&mut db, &owner, 2, Some(1)).await.is_empty());

        // An onchain sender's history also includes orders owned by the
        // placement contract, not just rows matching the sender's owner field.
        let contract = ByteArray([2u8; 20]);
        let onchain = history_uid(contract, 0xcc);
        orders::insert_order(
            &mut db,
            &orders::Order {
                uid: onchain,
                owner: contract,
                creation_timestamp: earlier - Duration::seconds(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        insert_onchain_order(
            &mut db,
            &EventIndex::default(),
            &OnchainOrderPlacement {
                order_uid: onchain,
                sender: owner,
                placement_error: None,
            },
        )
        .await
        .unwrap();
        jit_orders::insert(
            &mut db,
            &[jit_orders::JitOrder {
                uid: onchain,
                owner: contract,
                creation_timestamp: earlier,
                block_number: 4,
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let onchain_order = (onchain.0, contract, earlier - Duration::seconds(1));
        assert_eq!(
            user_orders(&mut db, &owner, 0, Some(2)).await,
            vec![(newer.0, owner, now), (older.0, owner, earlier)]
        );
        assert_eq!(
            user_orders(&mut db, &owner, 2, Some(2)).await,
            vec![onchain_order]
        );
        assert_eq!(
            user_orders(&mut db, &contract, 0, Some(10)).await,
            vec![onchain_order]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_user_orders_pagination_mixed_sources() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let owner = ByteArray([1u8; 20]);
        let other_owner = ByteArray([2u8; 20]);
        let now = DateTime::from_timestamp(1_000_000, 0).unwrap();
        let t = |secs| now - Duration::seconds(secs);
        let regular = history_uid(owner, 0xaa);
        let repeated = history_uid(owner, 0xbb);
        let tied = history_uid(owner, 0xcc);
        let overlap = history_uid(owner, 0xdd);
        let onchain = history_uid(other_owner, 0xee);

        for (uid, order_owner, date) in [
            (regular, owner, t(1)),
            (overlap, owner, t(4)),
            (onchain, other_owner, t(5)),
        ] {
            orders::insert_order(
                &mut db,
                &orders::Order {
                    uid,
                    owner: order_owner,
                    creation_timestamp: date,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        insert_onchain_order(
            &mut db,
            &EventIndex::default(),
            &OnchainOrderPlacement {
                order_uid: onchain,
                sender: owner,
                placement_error: None,
            },
        )
        .await
        .unwrap();

        let observations = [
            (repeated, t(3), 3, 0),
            (repeated, t(2), 4, 0),
            (repeated, t(3), 3, 1),
            (tied, t(3), 3, 2),
            (overlap, t(2), 4, 1),
        ];
        let jit_orders: Vec<_> = observations
            .into_iter()
            .map(
                |(uid, creation_timestamp, block_number, log_index)| jit_orders::JitOrder {
                    uid,
                    owner,
                    creation_timestamp,
                    block_number,
                    log_index,
                    ..Default::default()
                },
            )
            .collect();
        jit_orders::insert(&mut db, &jit_orders).await.unwrap();

        let expected = [
            (regular.0, owner, t(1)),
            (tied.0, owner, t(3)),
            (repeated.0, owner, t(3)),
            (overlap.0, owner, t(4)),
            (onchain.0, other_owner, t(5)),
        ];

        // Compare every page against the same ordered list. Equal timestamps,
        // repeated JIT observations and overlaps must not change page
        // boundaries.
        for limit in 1..=expected.len() {
            for offset in 0..=expected.len() {
                let end = (offset + limit).min(expected.len());
                let page = user_orders(
                    &mut db,
                    &owner,
                    i64::try_from(offset).unwrap(),
                    Some(i64::try_from(limit).unwrap()),
                )
                .await;
                assert_eq!(
                    page,
                    expected[offset..end],
                    "limit={limit}, offset={offset}"
                );
            }
        }
        assert_eq!(user_orders(&mut db, &owner, 0, None).await, expected);
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_user_orders_performance_many_users_with_some_orders() {
        // The following test can be used as performance test,
        // if the values for i and j are increased ->i=100
        // and j=1000 the query should still 10 ms
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        for i in 0..1u32 {
            let mut owner_bytes = i.to_ne_bytes().to_vec();
            owner_bytes.append(&mut vec![0; 20 - owner_bytes.len()]);
            let owner = ByteArray(owner_bytes.try_into().unwrap());
            for j in 0..10u32 {
                let mut i_as_bytes = i.to_ne_bytes().to_vec();
                let mut j_as_bytes = j.to_ne_bytes().to_vec();
                let mut order_uid_info = vec![0; 56 - i_as_bytes.len() - j_as_bytes.len()];
                order_uid_info.append(&mut j_as_bytes);
                i_as_bytes.append(&mut order_uid_info);
                let uid = ByteArray(i_as_bytes.try_into().unwrap());
                let order = orders::Order {
                    owner,
                    uid,
                    creation_timestamp: Utc::now(),
                    ..Default::default()
                };
                orders::insert_order(&mut db, &order).await.unwrap();
                if j % 10 == 0 {
                    let onchain_order = OnchainOrderPlacement {
                        order_uid: uid,
                        sender: owner,
                        placement_error: None,
                    };
                    let event_index = EventIndex::default();
                    insert_onchain_order(&mut db, &event_index, &onchain_order)
                        .await
                        .unwrap();
                }
            }
        }

        let now = std::time::Instant::now();
        let number_of_query_executions = 100;
        for _ in 0..number_of_query_executions {
            let _result = user_orders(&mut db, &ByteArray([2u8; 20]), 10, Some(10)).await;
        }
        let elapsed = now.elapsed();
        println!(
            "Time per execution {:?}",
            elapsed / number_of_query_executions
        );
        assert!(elapsed / number_of_query_executions < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_user_orders_performance_user_with_many_orders() {
        // The following test can be used as performance test close to prod env,
        // if the values for j increased ->j=100_000 query should still finish
        // below 200 ms
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        for i in 0..1u32 {
            let mut owner_bytes = i.to_ne_bytes().to_vec();
            owner_bytes.append(&mut vec![0; 20 - owner_bytes.len()]);
            let owner = ByteArray(owner_bytes.try_into().unwrap());
            for j in 0..10u32 {
                let mut i_as_bytes = i.to_ne_bytes().to_vec();
                let mut j_as_bytes = j.to_ne_bytes().to_vec();
                let mut order_uid_info = vec![0; 56 - i_as_bytes.len() - j_as_bytes.len()];
                order_uid_info.append(&mut j_as_bytes);
                i_as_bytes.append(&mut order_uid_info);
                let order = orders::Order {
                    owner,
                    uid: ByteArray(i_as_bytes.try_into().unwrap()),
                    creation_timestamp: Utc::now(),
                    ..Default::default()
                };
                orders::insert_order(&mut db, &order).await.unwrap();
            }
        }

        let now = std::time::Instant::now();
        let number_of_query_executions = 100;
        for _ in 0..number_of_query_executions {
            let _result = user_orders(&mut db, &ByteArray([0u8; 20]), 10, Some(10)).await;
        }
        let elapsed = now.elapsed();
        println!(
            "Time per execution {:?}",
            elapsed / number_of_query_executions
        );
        assert!(elapsed / number_of_query_executions < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_user_orders_correctness() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let owner = ByteArray([1u8; 20]);
        let other_owner = ByteArray([2u8; 20]);
        let now = Utc::now();
        let t = |secs: i64| now - Duration::seconds(secs);

        // Ordered newest→oldest: uid_a, uid_b, uid_c, uid_d, uid_e
        let uid_a = ByteArray([0xaau8; 56]); // orders only
        let uid_b = ByteArray([0xbbu8; 56]); // both orders AND jit_orders — must appear once
        let uid_c = ByteArray([0xccu8; 56]); // jit_orders only
        let uid_d = ByteArray([0xddu8; 56]); // orders only
        let uid_e = ByteArray([0xeeu8; 56]); // orders, owned by other_owner, sender = owner
        let uid_x = ByteArray([0xffu8; 56]); // other_owner — must never appear

        orders::insert_order(
            &mut db,
            &orders::Order {
                uid: uid_a,
                owner,
                creation_timestamp: t(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        orders::insert_order(
            &mut db,
            &orders::Order {
                uid: uid_b,
                owner,
                creation_timestamp: t(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // jit_orders primary key is (block_number, log_index) — use distinct
        // values.
        jit_orders::insert(
            &mut db,
            &[
                jit_orders::JitOrder {
                    uid: uid_b,
                    owner,
                    creation_timestamp: t(2),
                    block_number: 1,
                    ..Default::default()
                },
                jit_orders::JitOrder {
                    uid: uid_c,
                    owner,
                    creation_timestamp: t(3),
                    block_number: 2,
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();

        orders::insert_order(
            &mut db,
            &orders::Order {
                uid: uid_d,
                owner,
                creation_timestamp: t(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        orders::insert_order(
            &mut db,
            &orders::Order {
                uid: uid_e,
                owner: other_owner,
                creation_timestamp: t(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        insert_onchain_order(
            &mut db,
            &EventIndex::default(),
            &OnchainOrderPlacement {
                order_uid: uid_e,
                sender: owner,
                placement_error: None,
            },
        )
        .await
        .unwrap();

        orders::insert_order(
            &mut db,
            &orders::Order {
                uid: uid_x,
                owner: other_owner,
                creation_timestamp: t(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let uids_of = |v: Vec<Data>| v.into_iter().map(|(uid, _, _)| uid).collect::<Vec<_>>();

        // All results in order.
        let all = uids_of(user_orders(&mut db, &owner, 0, Some(100)).await);
        assert_eq!(all, vec![uid_a.0, uid_b.0, uid_c.0, uid_d.0, uid_e.0]);

        // uid_b is in both tables but must appear exactly once.
        assert_eq!(all.iter().filter(|&&u| u == uid_b.0).count(), 1);

        // First page: both rows come from orders.
        let page1 = uids_of(user_orders(&mut db, &owner, 0, Some(2)).await);
        assert_eq!(page1, vec![uid_a.0, uid_b.0]);

        // Second page: crosses the table boundary — uid_c from jit_orders,
        // uid_d from orders.
        let page2 = uids_of(user_orders(&mut db, &owner, 2, Some(2)).await);
        assert_eq!(page2, vec![uid_c.0, uid_d.0]);

        // Last page: onchain-sender order.
        let page3 = uids_of(user_orders(&mut db, &owner, 4, Some(10)).await);
        assert_eq!(page3, vec![uid_e.0]);

        // Unrelated address returns nothing.
        let none = user_orders(&mut db, &ByteArray([0xabu8; 20]), 0, Some(100)).await;
        assert!(none.is_empty());

        // One fill per arm of the union. uid_a and uid_b are in `orders` so
        // they split the 1000; uid_c only provides liquidity.
        let event = |log_index| EventIndex {
            block_number: 0,
            log_index,
        };
        let fill = |log_index, order_uid| {
            (
                event(log_index),
                Event::Trade(Trade {
                    order_uid,
                    ..Default::default()
                }),
            )
        };
        crate::events::append(
            &mut db,
            &[
                fill(0, uid_a),
                fill(1, uid_b),
                fill(2, uid_c),
                (event(3), Event::Settlement(Settlement::default())),
            ],
        )
        .await
        .unwrap();
        crate::trades::attribute_gas_cost(
            &mut db,
            event(3),
            BigDecimal::from(100),
            BigDecimal::from(10),
            &[],
        )
        .await
        .unwrap();
        let gas_costs = super::user_orders(&mut db, &owner, 0, Some(100))
            .map(|order| {
                let order = order.unwrap();
                (order.uid, order.gas_cost)
            })
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            gas_costs,
            vec![
                (uid_a, Some(BigDecimal::from(500))),
                // In both tables; the union keeps the `orders` row.
                (uid_b, Some(BigDecimal::from(500))),
                // Read through the `jit_orders` arm.
                (uid_c, Some(BigDecimal::from(0))),
                (uid_d, None),
                (uid_e, None),
            ]
        );
    }
}
