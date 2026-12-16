use std::time::Duration;

use aws_config::BehaviorVersion;
use aws_sdk_eventbridge::types::PutEventsRequestEntry;
use aws_smithy_types::Blob;
use serde_json::Value;
use sqlx::PgPool;

use crate::config::OutboxConfig;

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ATTEMPTS: i32 = 12;

#[derive(sqlx::FromRow)]
struct Delivery {
    id: i64,
    entity_id: String,
    payload: Value,
    destination: String,
    detail_type: Option<String>,
    attempts: i32,
}

pub(crate) async fn run(
    pool: PgPool,
    config: OutboxConfig,
) -> eyre::Result<()> {
    let sdk = aws_config::load_defaults(BehaviorVersion::latest()).await;
    let eventbridge = config
        .transactions
        .as_ref()
        .map(|_| aws_sdk_eventbridge::Client::new(&sdk));
    let kinesis = config
        .relayer_stream_arn
        .as_ref()
        .map(|_| aws_sdk_kinesis::Client::new(&sdk));

    loop {
        let mut worked = false;
        if let Some((client, target)) =
            eventbridge.as_ref().zip(config.transactions.as_ref())
        {
            if let Some(delivery) = claim(
                &pool,
                "transactions",
                &target.bus,
                Some(&target.detail_type),
            )
            .await?
            {
                let entry = PutEventsRequestEntry::builder()
                    .event_bus_name(&delivery.destination)
                    .source("transaction.updates")
                    .set_detail_type(delivery.detail_type.clone())
                    .detail(delivery.payload.to_string())
                    .build();
                let result = tokio::time::timeout(
                    SEND_TIMEOUT,
                    client.put_events().entries(entry).send(),
                )
                .await;
                let delivered = matches!(result, Ok(Ok(response)) if response.failed_entry_count() == 0
                    && response.entries().first().is_some_and(|entry| entry.event_id().is_some()));
                finish(&pool, "transactions", delivery, delivered).await?;
                worked = true;
            }
        }
        if let Some((client, arn)) =
            kinesis.as_ref().zip(config.relayer_stream_arn.as_ref())
        {
            if let Some(mut delivery) =
                claim(&pool, "relayers", arn, None).await?
            {
                // Stable across retries so the reader can deduplicate an ambiguous publish.
                delivery.payload["eventID"] = Value::String(format!(
                    "tx-sitter-monolith:{}",
                    delivery.id
                ));
                let request = client
                    .put_record()
                    .stream_arn(&delivery.destination)
                    .partition_key(&delivery.entity_id)
                    .data(Blob::new(delivery.payload.to_string().into_bytes()))
                    .send();
                let delivered = matches!(
                    tokio::time::timeout(SEND_TIMEOUT, request).await,
                    Ok(Ok(_))
                );
                finish(&pool, "relayers", delivery, delivered).await?;
                worked = true;
            }
        }
        if !worked {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

async fn claim(
    pool: &PgPool,
    stream: &str,
    destination: &str,
    detail_type: Option<&str>,
) -> sqlx::Result<Option<Delivery>> {
    sqlx::query_as(
        r#"
        WITH candidate AS (
            SELECT event.id FROM aws_outbox event
            WHERE event.stream = $1 AND event.delivered_at IS NULL
              AND event.failed_at IS NULL AND event.next_attempt_at <= now()
              AND NOT EXISTS (
                  SELECT 1 FROM aws_outbox previous
                  WHERE previous.stream = event.stream AND previous.entity_id = event.entity_id
                    AND previous.id < event.id AND previous.delivered_at IS NULL
              )
            ORDER BY event.id
            LIMIT 1
            FOR UPDATE SKIP LOCKED
        )
        UPDATE aws_outbox event
        SET destination = COALESCE(event.destination, $2),
            detail_type = COALESCE(event.detail_type, $3),
            next_attempt_at = now() + interval '30 seconds',
            attempts = attempts + 1
        FROM candidate
        WHERE event.id = candidate.id
        RETURNING event.id, entity_id, payload, destination, detail_type, attempts
        "#,
    )
    .bind(stream)
    .bind(destination)
    .bind(detail_type)
    .fetch_optional(pool)
    .await
}

async fn finish(
    pool: &PgPool,
    stream: &'static str,
    delivery: Delivery,
    delivered: bool,
) -> eyre::Result<()> {
    let abandoned = !delivered && delivery.attempts >= MAX_ATTEMPTS;
    let delay = 2_i64.pow(delivery.attempts.min(8) as u32)
        + i64::from(rand::random::<u8>() % 8);
    sqlx::query(
        r#"
        UPDATE aws_outbox
        SET delivered_at = CASE WHEN $3 THEN now() END,
            failed_at = CASE WHEN $4 THEN now() END,
            next_attempt_at = now() + $5 * interval '1 second'
        WHERE id = $1 AND attempts = $2 AND delivered_at IS NULL
        "#,
    )
    .bind(delivery.id)
    .bind(delivery.attempts)
    .bind(delivered)
    .bind(abandoned)
    .bind(delay as f64)
    .execute(pool)
    .await?;
    if !delivered {
        metrics::counter!("aws_outbox_delivery_failed", "stream" => stream)
            .increment(1);
        if abandoned {
            tracing::error!(
                stream,
                event_id = delivery.id,
                attempts = delivery.attempts,
                "AWS event is awaiting replay"
            );
        } else {
            tracing::warn!(
                stream,
                event_id = delivery.id,
                attempts = delivery.attempts,
                "AWS event delivery failed"
            );
        }
    }
    Ok(())
}
