//! PostgreSQL journal for a party consuming a single ordered SNS FIFO stream.
//!
//! The service owns migrations, request decoding, transaction deadlines and SQS
//! receipts. Store a replayable body or a durable party-local reference before
//! acknowledging the receipt. Duplicate delivery of the same sequence keeps the
//! original input. A new publish with a different sequence needs application-level
//! deduplication by request ID.
//!
//! Use `ingested_requests` keyed by normalized sequence and
//! `persistent_state` keyed by (domain, key). Seed the JSONB value at
//! `(db_ingest, completed_sequence_number)` with JSON null for an empty journal.
//! At startup apply committed peer effects and their completion marks together,
//! then release remaining claims before reading the oldest pending rows. Do not
//! trim a lagging party's unjournaled queue receipts.

use eyre::{ensure, eyre, Context, Result};
use sqlx::{types::Json, PgPool, Postgres, Transaction};

pub const SNS_SEQUENCE_NUMBER_WIDTH: usize = 40;
const INGEST_STATE_DOMAIN: &str = "db_ingest";
const COMPLETED_SEQUENCE_NUMBER_KEY: &str = "completed_sequence_number";

#[derive(sqlx::FromRow, Clone, PartialEq, Eq)]
pub struct IngestedRequest {
    pub sequence_number: String,
    pub message_body: String,
}

impl std::fmt::Debug for IngestedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestedRequest")
            .field("sequence_number", &self.sequence_number)
            .finish_non_exhaustive()
    }
}

/// Pad SNS sequence numbers so lexicographic order matches numeric order.
pub fn normalize_sns_sequence_number(sequence_number: &str) -> Result<String> {
    let parsed = sequence_number.parse::<u128>()?;
    Ok(format!(
        "{parsed:0width$}",
        width = SNS_SEQUENCE_NUMBER_WIDTH
    ))
}

fn validate_completed_sequence_number(sequence_number: Option<String>) -> Result<Option<String>> {
    if let Some(sequence_number) = &sequence_number {
        ensure!(
            normalize_sns_sequence_number(sequence_number)
                .wrap_err("invalid ingested request completion watermark")?
                == *sequence_number,
            "ingested request completion watermark is not normalized"
        );
    }
    Ok(sequence_number)
}

/// Insert once per SNS sequence. Commit the caller's transaction before SQS
/// deletion, including on duplicate delivery. Leave the receipt on any error.
pub async fn insert_ingested_request_tx(
    tx: &mut Transaction<'_, Postgres>,
    sequence_number: &str,
    message_body: &str,
    is_valid: bool,
) -> Result<bool> {
    let normalized_sequence_number = normalize_sns_sequence_number(sequence_number)?;
    let Json(completed): Json<Option<String>> = sqlx::query_scalar(
        r#"
        SELECT "value" FROM persistent_state
        WHERE domain = $1 AND "key" = $2
        FOR SHARE
        "#,
    )
    .bind(INGEST_STATE_DOMAIN)
    .bind(COMPLETED_SEQUENCE_NUMBER_KEY)
    .fetch_one(&mut **tx)
    .await
    .wrap_err("failed to lock ingested request completion watermark for admission")?;
    let completed = validate_completed_sequence_number(completed)?;
    if let Some(completed) = completed
        .as_deref()
        .filter(|completed| normalized_sequence_number.as_str() <= *completed)
    {
        let retained: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ingested_requests WHERE sequence_number = $1)",
        )
        .bind(&normalized_sequence_number)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(
            retained,
            "cannot admit absent ingested request {normalized_sequence_number} at or below completed watermark {}; leave the SQS message unacknowledged and investigate replay or ordering",
            completed
        );
        return Ok(false);
    }
    let result = sqlx::query(
        r#"
        INSERT INTO ingested_requests (sequence_number, message_body, is_valid)
        VALUES ($1, $2, $3)
        ON CONFLICT (sequence_number) DO NOTHING
        "#,
    )
    .bind(normalized_sequence_number)
    .bind(message_body)
    .bind(is_valid)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() == 1)
}

// A previous process may finish persisting a claim after startup released it.
// Exclude persisted rows both here and at claim time.
pub async fn count_pending_ingested_requests(pool: &PgPool) -> Result<i64> {
    let count: (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(*)
        FROM ingested_requests
        WHERE consumed_batch_id IS NULL
          AND persisted_at IS NULL
          AND is_valid IS NOT FALSE
        "#,
    )
    .fetch_one(pool)
    .await?;
    Ok(count.0)
}

pub async fn pending_ingested_requests(pool: &PgPool, limit: u32) -> Result<Vec<IngestedRequest>> {
    let rows = sqlx::query_as::<_, IngestedRequest>(
        r#"
        SELECT sequence_number, message_body
        FROM ingested_requests
        WHERE consumed_batch_id IS NULL
          AND persisted_at IS NULL
          AND is_valid IS NOT FALSE
        ORDER BY sequence_number
        LIMIT $1
        "#,
    )
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Claim the normalized keys returned by `pending_ingested_requests`. A partial
/// claim is an error. Roll back the transaction or stop and release claims on
/// restart if the update ran directly on a pool.
pub async fn mark_ingested_requests_consumed<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    sequence_numbers: &[String],
    batch_id: u64,
) -> Result<()> {
    if sequence_numbers.is_empty() {
        return Ok(());
    }

    let result = sqlx::query(
        r#"
        UPDATE ingested_requests
        SET consumed_batch_id = $1
        WHERE sequence_number = ANY($2::text[])
          AND consumed_batch_id IS NULL
          AND persisted_at IS NULL
        "#,
    )
    .bind(i64::try_from(batch_id).wrap_err("ingestion batch ID exceeds BIGINT")?)
    .bind(sequence_numbers)
    .execute(executor)
    .await?;

    if result.rows_affected() != sequence_numbers.len() as u64 {
        return Err(eyre!(
            "marked {} ingested request rows consumed, expected {}",
            result.rows_affected(),
            sequence_numbers.len()
        ));
    }

    Ok(())
}

/// Mark individual rows in the result transaction. Batch IDs restart each boot,
/// so only sequence numbers identify rows across restarts. Check the returned
/// count before committing. A missing or already completed key changes no rows.
pub async fn mark_ingested_requests_persisted_tx(
    tx: &mut Transaction<'_, Postgres>,
    sequence_numbers: &[String],
) -> Result<u64> {
    if sequence_numbers.is_empty() {
        return Ok(0);
    }

    for sequence_number in sequence_numbers {
        ensure!(
            normalize_sns_sequence_number(sequence_number)
                .wrap_err("invalid ingested request sequence number")?
                == *sequence_number,
            "ingested request sequence number is not normalized"
        );
    }
    let completed = lock_completed_ingested_sequence_number_tx(tx).await?;

    let persisted: Vec<String> = sqlx::query_scalar(
        r#"
        UPDATE ingested_requests
        SET persisted_at = now()
        WHERE sequence_number = ANY($1::text[])
          AND persisted_at IS NULL
        RETURNING sequence_number
        "#,
    )
    .bind(sequence_numbers)
    .fetch_all(&mut **tx)
    .await?;

    advance_completed_ingested_sequence_number_tx(
        tx,
        completed.as_deref(),
        persisted.iter().max().map(String::as_str),
    )
    .await?;

    Ok(persisted.len() as u64)
}

#[derive(Debug, thiserror::Error)]
#[error("marked {marked} of {expected} claimed requests persisted")]
pub struct IngestionCompletionMismatch {
    pub expected: u64,
    pub marked: u64,
}

/// Require one newly completed row per supplied sequence. Roll back the result
/// transaction on error, since a partial update may have advanced the watermark.
pub async fn mark_ingested_requests_persisted_exact_tx(
    tx: &mut Transaction<'_, Postgres>,
    sequence_numbers: &[String],
) -> Result<()> {
    let marked = mark_ingested_requests_persisted_tx(tx, sequence_numbers).await?;
    let expected = sequence_numbers.len() as u64;
    ensure!(
        marked == expected,
        IngestionCompletionMismatch { expected, marked }
    );
    Ok(())
}

/// Highest durably completed sequence, independent of retained journal rows.
pub async fn completed_ingested_sequence_number(pool: &PgPool) -> Result<Option<String>> {
    let Json(completed): Json<Option<String>> = sqlx::query_scalar(
        r#"
        SELECT "value" FROM persistent_state
        WHERE domain = $1 AND "key" = $2
        "#,
    )
    .bind(INGEST_STATE_DOMAIN)
    .bind(COMPLETED_SEQUENCE_NUMBER_KEY)
    .fetch_one(pool)
    .await
    .wrap_err("failed to read ingested request completion watermark")?;
    validate_completed_sequence_number(completed)
}

/// Reconcile writes from older processes before advertising startup progress.
pub async fn reconcile_completed_ingested_sequence_number(pool: &PgPool) -> Result<Option<String>> {
    let mut tx = pool.begin().await?;
    let completed = lock_completed_ingested_sequence_number_tx(&mut tx).await?;
    let retained: (Option<String>,) = sqlx::query_as(
        "SELECT MAX(sequence_number) FROM ingested_requests WHERE persisted_at IS NOT NULL",
    )
    .fetch_one(&mut *tx)
    .await?;
    let retained = validate_completed_sequence_number(retained.0)?;
    let reconciled = completed.clone().max(retained);
    advance_completed_ingested_sequence_number_tx(
        &mut tx,
        completed.as_deref(),
        reconciled.as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(reconciled)
}

async fn lock_completed_ingested_sequence_number_tx(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Option<String>> {
    let Json(completed): Json<Option<String>> = sqlx::query_scalar(
        r#"
        SELECT "value" FROM persistent_state
        WHERE domain = $1 AND "key" = $2
        FOR UPDATE
        "#,
    )
    .bind(INGEST_STATE_DOMAIN)
    .bind(COMPLETED_SEQUENCE_NUMBER_KEY)
    .fetch_one(&mut **tx)
    .await
    .wrap_err("failed to lock ingested request completion watermark")?;
    validate_completed_sequence_number(completed)
}

async fn advance_completed_ingested_sequence_number_tx(
    tx: &mut Transaction<'_, Postgres>,
    completed: Option<&str>,
    candidate: Option<&str>,
) -> Result<()> {
    if let Some(candidate) = candidate {
        if completed.is_none_or(|completed| candidate > completed) {
            sqlx::query(
                r#"
                UPDATE persistent_state SET "value" = $1
                WHERE domain = $2 AND "key" = $3
                "#,
            )
            .bind(Json(candidate))
            .bind(INGEST_STATE_DOMAIN)
            .bind(COMPLETED_SEQUENCE_NUMBER_KEY)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

/// Mark an entire recovered prefix in the same transaction as its effects.
/// Only use this when peer agreement proves every valid request through the
/// frontier is settled. Otherwise mark the individual recovered sequences.
pub async fn mark_ingested_requests_persisted_up_to_tx(
    tx: &mut Transaction<'_, Postgres>,
    frontier: &str,
) -> Result<u64> {
    validate_completed_sequence_number(Some(frontier.to_owned()))?;
    let completed = lock_completed_ingested_sequence_number_tx(tx).await?;
    let result = sqlx::query(
        r#"
        UPDATE ingested_requests
        SET persisted_at = now()
        WHERE sequence_number <= $1
          AND persisted_at IS NULL
        "#,
    )
    .bind(frontier)
    .execute(&mut **tx)
    .await?;
    advance_completed_ingested_sequence_number_tx(tx, completed.as_deref(), Some(frontier)).await?;

    Ok(result.rows_affected())
}

/// At startup, release only the inputs for the unfinished modifications being
/// discarded. The caller must fence live writers, map each modification to one
/// sequence and roll back the whole recovery transaction on error.
///
/// PostgreSQL counts already unclaimed rows too. This makes a second recovery
/// safe while still requiring a distinct, valid, nonempty input for every key.
pub async fn release_retryable_ingested_requests_tx(
    tx: &mut Transaction<'_, Postgres>,
    sequence_numbers: &[String],
) -> Result<()> {
    if sequence_numbers.is_empty() {
        return Ok(());
    }
    for key in sequence_numbers {
        ensure!(
            normalize_sns_sequence_number(key)? == *key,
            "recovery sequence number is not normalized"
        );
    }
    let released = sqlx::query(
        r#"
        UPDATE ingested_requests
        SET consumed_batch_id = NULL
        WHERE sequence_number = ANY($1::text[])
          AND persisted_at IS NULL
          AND is_valid
          AND message_body <> ''
        "#,
    )
    .bind(sequence_numbers)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    ensure!(
        released == sequence_numbers.len() as u64,
        "found {released} retryable ingested requests for {} unfinished modifications",
        sequence_numbers.len()
    );
    Ok(())
}

/// Releases claims that were never persisted (crash/restart recovery). Batch ids
/// restart at 1 on boot, so a claim without a persist mark can never be trusted.
/// Returns rows affected.
pub async fn reset_unpersisted_ingested_claims(pool: &PgPool) -> Result<u64> {
    let result = sqlx::query(
        r#"
        UPDATE ingested_requests
        SET consumed_batch_id = NULL
        WHERE consumed_batch_id IS NOT NULL
          AND persisted_at IS NULL
        "#,
    )
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{postgres::PgPoolOptions, Executor};

    #[test]
    fn fifo_keys_sort_numerically_and_reject_invalid_sequences() -> Result<()> {
        assert!(normalize_sns_sequence_number("9")? < normalize_sns_sequence_number("10")?);
        assert_eq!(
            normalize_sns_sequence_number("09")?,
            normalize_sns_sequence_number("9")?
        );
        assert_eq!(
            normalize_sns_sequence_number(&u128::MAX.to_string())?.len(),
            40
        );
        for invalid in ["", "-1", "1.5", "340282366920938463463374607431768211456"] {
            assert!(normalize_sns_sequence_number(invalid).is_err());
        }
        Ok(())
    }

    async fn journal_pool() -> Result<PgPool> {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("DATABASE_URL")?)
            .await?;
        pool.execute(sqlx::raw_sql(
            r#"
            CREATE TEMP TABLE ingested_requests (
                sequence_number TEXT PRIMARY KEY CHECK (char_length(sequence_number) = 40),
                message_body TEXT NOT NULL, is_valid BOOLEAN DEFAULT true,
                consumed_batch_id BIGINT, persisted_at TIMESTAMPTZ
            );
            CREATE TEMP TABLE persistent_state (
                domain TEXT, "key" TEXT, "value" JSONB NOT NULL, PRIMARY KEY (domain, "key")
            );
            INSERT INTO persistent_state VALUES ('db_ingest', 'completed_sequence_number', 'null');
            "#,
        ))
        .await?;
        Ok(pool)
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL pointing to PostgreSQL"]
    async fn exact_completion_rejects_partial_updates_and_allows_retry() -> Result<()> {
        let pool = journal_pool().await?;
        let key = normalize_sns_sequence_number("9")?;
        let mut tx = pool.begin().await?;
        assert!(insert_ingested_request_tx(&mut tx, &key, "first", true).await?);
        tx.commit().await?;

        for other in [normalize_sns_sequence_number("10")?, key.clone()] {
            let mut tx = pool.begin().await?;
            let err = mark_ingested_requests_persisted_exact_tx(&mut tx, &[key.clone(), other])
                .await
                .unwrap_err();
            let mismatch = err.downcast::<IngestionCompletionMismatch>()?;
            assert_eq!((mismatch.marked, mismatch.expected), (1, 2));
            tx.rollback().await?;
            assert_eq!(completed_ingested_sequence_number(&pool).await?, None);
            assert_eq!(count_pending_ingested_requests(&pool).await?, 1);
        }

        let mut tx = pool.begin().await?;
        mark_ingested_requests_persisted_exact_tx(&mut tx, &[]).await?;
        mark_ingested_requests_persisted_exact_tx(&mut tx, std::slice::from_ref(&key)).await?;
        tx.commit().await?;
        assert_eq!(completed_ingested_sequence_number(&pool).await?, Some(key));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL pointing to PostgreSQL"]
    async fn recovery_releases_only_distinct_retryable_inputs() -> Result<()> {
        let pool = journal_pool().await?;
        let mut tx = pool.begin().await?;
        let completed = normalize_sns_sequence_number("1")?;
        let invalid = normalize_sns_sequence_number("2")?;
        let erased = normalize_sns_sequence_number("3")?;
        let retry = normalize_sns_sequence_number("4")?;
        let unrelated = normalize_sns_sequence_number("5")?;
        let missing = normalize_sns_sequence_number("6")?;
        insert_ingested_request_tx(&mut tx, &completed, "done", true).await?;
        insert_ingested_request_tx(&mut tx, &invalid, "invalid", false).await?;
        insert_ingested_request_tx(&mut tx, &erased, "", true).await?;
        insert_ingested_request_tx(&mut tx, &retry, "retry", true).await?;
        insert_ingested_request_tx(&mut tx, &unrelated, "other", true).await?;
        mark_ingested_requests_consumed(&mut *tx, &[retry.clone(), unrelated, erased.clone()], 1)
            .await?;
        mark_ingested_requests_persisted_exact_tx(&mut tx, std::slice::from_ref(&completed))
            .await?;
        tx.commit().await?;

        for other in [completed.clone(), invalid, erased, retry.clone(), missing] {
            let mut tx = pool.begin().await?;
            let err = release_retryable_ingested_requests_tx(&mut tx, &[retry.clone(), other])
                .await
                .unwrap_err();
            assert!(err.to_string().contains("found 1 retryable"));
            tx.rollback().await?;
            assert_eq!(count_pending_ingested_requests(&pool).await?, 0);
        }

        let mut tx = pool.begin().await?;
        release_retryable_ingested_requests_tx(&mut tx, &[]).await?;
        release_retryable_ingested_requests_tx(&mut tx, std::slice::from_ref(&retry)).await?;
        release_retryable_ingested_requests_tx(&mut tx, std::slice::from_ref(&retry)).await?;
        tx.commit().await?;
        let pending = pending_ingested_requests(&pool, 5).await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].sequence_number, retry);
        assert_eq!(
            completed_ingested_sequence_number(&pool).await?,
            Some(completed)
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL pointing to PostgreSQL"]
    async fn restart_retries_only_uncommitted_inputs_in_fifo_order() -> Result<()> {
        let pool = journal_pool().await?;
        let mut tx = pool.begin().await?;
        assert!(insert_ingested_request_tx(&mut tx, "10", "second", true).await?);
        assert!(insert_ingested_request_tx(&mut tx, "9", "first", true).await?);
        assert!(insert_ingested_request_tx(&mut tx, "8", "invalid", false).await?);
        assert!(!insert_ingested_request_tx(&mut tx, "09", "duplicate", true).await?);
        tx.commit().await?;

        let keys = [
            normalize_sns_sequence_number("9")?,
            normalize_sns_sequence_number("10")?,
        ];
        mark_ingested_requests_consumed(&pool, &keys, 1).await?;
        let mut tx = pool.begin().await?;
        assert_eq!(
            mark_ingested_requests_persisted_tx(&mut tx, &keys).await?,
            2
        );
        tx.rollback().await?;

        // All receipts are gone, but nobody committed a result.
        assert_eq!(completed_ingested_sequence_number(&pool).await?, None);
        assert_eq!(reset_unpersisted_ingested_claims(&pool).await?, 2);
        let pending = pending_ingested_requests(&pool, 3).await?;
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].message_body, "first");
        assert_eq!(pending[1].message_body, "second");

        // A peer completed the first request. Its recovered result and mark commit together.
        mark_ingested_requests_consumed(&pool, &keys, 2).await?;
        let mut tx = pool.begin().await?;
        assert_eq!(
            mark_ingested_requests_persisted_tx(&mut tx, &keys[..1]).await?,
            1
        );
        tx.commit().await?;
        assert_eq!(reset_unpersisted_ingested_claims(&pool).await?, 1);
        assert_eq!(pending_ingested_requests(&pool, 3).await?, pending[1..]);
        assert_eq!(
            completed_ingested_sequence_number(&pool).await?.as_ref(),
            Some(&keys[0])
        );
        Ok(())
    }
}
