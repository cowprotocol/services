use {
    crate::{Address, auction::AuctionId},
    chrono::{DateTime, Utc},
    sqlx::PgConnection,
    tracing::instrument,
};

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct SettlementExecution {
    pub auction_id: AuctionId,
    pub solver: Address,
    pub solution_uid: i64,
    pub start_timestamp: DateTime<Utc>,
    pub end_timestamp: Option<DateTime<Utc>>,
    pub start_block: i64,
    pub end_block: Option<i64>,
    pub deadline_block: i64,
    pub outcome: Option<String>,
}

/// Inserts the start of a settlement execution. `ON CONFLICT DO NOTHING`
/// keeps this write order independent with respect to [`upsert`]: if the end
/// write already created the row this is a no-op.
#[instrument(skip_all)]
pub async fn insert(
    ex: &mut PgConnection,
    auction_id: AuctionId,
    solver: Address,
    solution_uid: i64,
    start_timestamp: DateTime<Utc>,
    start_block: i64,
    deadline_block: i64,
) -> Result<(), sqlx::Error> {
    const QUERY: &str = r#"
INSERT INTO settlement_executions (auction_id, solver, solution_uid, start_timestamp, start_block, deadline_block)
VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT (auction_id, solver, solution_uid) DO NOTHING
    ;"#;

    sqlx::query(QUERY)
        .bind(auction_id)
        .bind(solver)
        .bind(solution_uid)
        .bind(start_timestamp)
        .bind(start_block)
        .bind(deadline_block)
        .execute(ex)
        .await?;

    Ok(())
}

/// Fields for [`upsert`]. End columns are required because that write always
/// stores an outcome.
#[derive(Clone, Debug)]
pub struct Upsert {
    pub auction_id: AuctionId,
    pub solver: Address,
    pub solution_uid: i64,
    pub start_timestamp: DateTime<Utc>,
    pub start_block: i64,
    pub deadline_block: i64,
    pub end_timestamp: DateTime<Utc>,
    pub end_block: i64,
    pub outcome: String,
}

/// Writes the end of a settlement execution. Implemented as an upsert so the
/// write is order independent with respect to [`insert`]: if the started
/// insert has not committed yet (or failed entirely) this creates the row
/// with the start fields, otherwise it only fills in the end fields.
#[instrument(skip_all)]
pub async fn upsert(ex: &mut PgConnection, execution: &Upsert) -> Result<(), sqlx::Error> {
    const QUERY: &str = r#"
INSERT INTO settlement_executions
    (auction_id, solver, solution_uid, start_timestamp, start_block, deadline_block,
     end_timestamp, end_block, outcome)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
ON CONFLICT (auction_id, solver, solution_uid) DO UPDATE
SET end_timestamp = EXCLUDED.end_timestamp,
    end_block = EXCLUDED.end_block,
    outcome = EXCLUDED.outcome
    ;"#;

    sqlx::query(QUERY)
        .bind(execution.auction_id)
        .bind(execution.solver)
        .bind(execution.solution_uid)
        .bind(execution.start_timestamp)
        .bind(execution.start_block)
        .bind(execution.deadline_block)
        .bind(execution.end_timestamp)
        .bind(execution.end_block)
        .bind(&execution.outcome)
        .execute(ex)
        .await?;

    Ok(())
}

#[instrument(skip_all)]
pub async fn read_by_auction_ids(
    ex: &mut PgConnection,
    auction_ids: &[AuctionId],
) -> Result<Vec<SettlementExecution>, sqlx::Error> {
    const QUERY: &str = r#"
SELECT auction_id, solver, solution_uid, start_timestamp, end_timestamp,
       start_block, end_block, deadline_block, outcome
FROM settlement_executions
WHERE auction_id = ANY($1)
ORDER BY auction_id, start_timestamp
    "#;
    sqlx::query_as(QUERY).bind(auction_ids).fetch_all(ex).await
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::byte_array::ByteArray,
        chrono::Timelike,
        sqlx::{Connection, PgConnection},
    };

    #[tokio::test]
    #[ignore]
    async fn postgres_roundtrip() {
        let mut db = PgConnection::connect("postgresql://").await.unwrap();
        let mut db = db.begin().await.unwrap();
        crate::clear_DANGER_(&mut db).await.unwrap();

        let auction_id = 1;
        let solver_a = ByteArray([1u8; 20]);
        let solver_b = ByteArray([2u8; 20]);
        let start_timestamp = now_truncated_to_microseconds();
        let start_block = 1;
        let deadline_block = 10;

        insert(
            &mut db,
            auction_id,
            solver_a,
            1,
            start_timestamp,
            start_block,
            deadline_block,
        )
        .await
        .unwrap();

        insert(
            &mut db,
            auction_id,
            solver_a,
            2,
            start_timestamp,
            start_block,
            deadline_block,
        )
        .await
        .unwrap();
        insert(
            &mut db,
            auction_id,
            solver_b,
            1,
            start_timestamp,
            start_block,
            deadline_block,
        )
        .await
        .unwrap();

        let output = fetch(&mut db, auction_id).await.unwrap();
        assert_eq!(output.len(), 3);
        let expected_a = SettlementExecution {
            auction_id,
            solver: solver_a,
            solution_uid: 1,
            start_timestamp,
            end_timestamp: None,
            start_block,
            end_block: None,
            deadline_block,
            outcome: None,
        };
        let expected_b = SettlementExecution {
            auction_id,
            solver: solver_a,
            solution_uid: 2,
            start_timestamp,
            end_timestamp: None,
            start_block,
            end_block: None,
            deadline_block,
            outcome: None,
        };
        let expected_c = SettlementExecution {
            auction_id,
            solver: solver_b,
            solution_uid: 1,
            start_timestamp,
            end_timestamp: None,
            start_block,
            end_block: None,
            deadline_block,
            outcome: None,
        };
        assert!(output.contains(&expected_a));
        assert!(output.contains(&expected_b));
        assert!(output.contains(&expected_c));

        let end_timestamp_a = now_truncated_to_microseconds();
        let end_block_a = 8;
        let success_outcome = "success".to_string();
        let failure_outcome = "failure".to_string();
        upsert(
            &mut db,
            &Upsert {
                auction_id,
                solver: solver_a,
                solution_uid: 1,
                start_timestamp,
                start_block,
                deadline_block,
                end_timestamp: end_timestamp_a,
                end_block: end_block_a,
                outcome: success_outcome.clone(),
            },
        )
        .await
        .unwrap();
        upsert(
            &mut db,
            &Upsert {
                auction_id,
                solver: solver_a,
                solution_uid: 2,
                start_timestamp,
                start_block,
                deadline_block,
                end_timestamp: end_timestamp_a,
                end_block: end_block_a,
                outcome: failure_outcome.clone(),
            },
        )
        .await
        .unwrap();

        let end_timestamp_b = now_truncated_to_microseconds();
        let end_block_b = 10;
        upsert(
            &mut db,
            &Upsert {
                auction_id,
                solver: solver_b,
                solution_uid: 1,
                start_timestamp,
                start_block,
                deadline_block,
                end_timestamp: end_timestamp_b,
                end_block: end_block_b,
                outcome: success_outcome.clone(),
            },
        )
        .await
        .unwrap();

        let output = fetch(&mut db, auction_id).await.unwrap();
        assert_eq!(output.len(), 3);
        let expected_a = SettlementExecution {
            auction_id,
            solver: solver_a,
            solution_uid: 1,
            start_timestamp,
            end_timestamp: Some(end_timestamp_a),
            start_block,
            end_block: Some(end_block_a),
            deadline_block,
            outcome: Some(success_outcome.clone()),
        };
        let expected_b = SettlementExecution {
            auction_id,
            solver: solver_a,
            solution_uid: 2,
            start_timestamp,
            end_timestamp: Some(end_timestamp_a),
            start_block,
            end_block: Some(end_block_a),
            deadline_block,
            outcome: Some(failure_outcome),
        };
        let expected_c = SettlementExecution {
            auction_id,
            solver: solver_b,
            solution_uid: 1,
            start_timestamp,
            end_timestamp: Some(end_timestamp_b),
            start_block,
            end_block: Some(end_block_b),
            deadline_block,
            outcome: Some(success_outcome),
        };
        assert!(output.contains(&expected_a));
        assert!(output.contains(&expected_b));
        assert!(output.contains(&expected_c));
    }

    async fn fetch(
        ex: &mut PgConnection,
        auction_id: AuctionId,
    ) -> Result<Vec<super::SettlementExecution>, sqlx::Error> {
        const QUERY: &str = r#"SELECT * FROM settlement_executions WHERE auction_id = $1;"#;

        sqlx::query_as(QUERY).bind(auction_id).fetch_all(ex).await
    }

    /// In the DB we use `timestampz` which doesn't store nanoseconds, so we
    /// truncate them to make the comparison work.
    fn now_truncated_to_microseconds() -> DateTime<Utc> {
        Utc::now().with_nanosecond(0).unwrap()
    }
}
