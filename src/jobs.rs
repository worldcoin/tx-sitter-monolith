use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ethers_core::types::U256;
use eyre::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app::App;
use crate::chain::{calldata, contract_call, contract_uint, rpc, RPC_TIMEOUT};
use crate::task_runner::TaskRunner;
use crate::transactions::Submission;

mod alerts;
mod funding;
mod paymaster;
mod staging_roots;

const RUN_TIMEOUT: Duration = Duration::from_secs(240);

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    pub paymaster: Option<paymaster::Config>,
    pub staging_roots: Option<staging_roots::Config>,
    #[serde(default)]
    pub automatic_funding: Vec<funding::Config>,
    #[serde(default)]
    pub funding_alerts: Vec<alerts::Rule>,
}

impl JobConfig {
    pub(crate) fn validate(&self) -> eyre::Result<()> {
        if let Some(paymaster) = &self.paymaster {
            paymaster.validate()?;
        }
        if let Some(roots) = &self.staging_roots {
            roots.validate()?;
        }
        funding::validate(&self.automatic_funding)?;
        alerts::validate(&self.funding_alerts)?;
        Ok(())
    }
}

pub(crate) fn start(runner: &TaskRunner<App>, config: &JobConfig) {
    if let Some(config) = &config.paymaster {
        paymaster::start(runner, config);
    }
    if let Some(config) = &config.staging_roots {
        staging_roots::start(runner, config);
    }
    for config in &config.automatic_funding {
        funding::start(runner, config);
    }
    alerts::start(runner, &config.funding_alerts);
}

pub(crate) fn schedule<F, Fut>(
    runner: &TaskRunner<App>,
    name: &'static str,
    key: String,
    interval: i64,
    offset: i64,
    run: F,
) where
    F: Fn(Arc<App>, i64) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = eyre::Result<()>> + Send + 'static,
{
    runner.add_task(format!("{name} ({key})"), move |app: Arc<App>| {
        let run = run.clone();
        let id = format!("{name}:{key}");
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(10));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let slot = (chrono::Utc::now().timestamp() - offset).div_euclid(interval);
                let token = Uuid::new_v4();
                let claimed = sqlx::query(
                    r#"
                    INSERT INTO aws_job_runs (job_id, slot, lease_token, lease_until)
                    VALUES ($1, $2, $3::uuid, now() + interval '5 minutes')
                    ON CONFLICT (job_id) DO UPDATE SET slot = EXCLUDED.slot,
                        lease_token = EXCLUDED.lease_token, lease_until = EXCLUDED.lease_until,
                        completed_at = NULL
                    WHERE aws_job_runs.lease_until < now()
                      AND (aws_job_runs.slot < EXCLUDED.slot OR
                           (aws_job_runs.slot = EXCLUDED.slot AND aws_job_runs.completed_at IS NULL))
                    "#,
                )
                .bind(&id).bind(slot).bind(token.to_string()).execute(&app.db.pool).await
                .wrap_err("Claiming scheduled job")?;
                if claimed.rows_affected() == 0 {
                    continue;
                }

                let started = Instant::now();
                match tokio::time::timeout(RUN_TIMEOUT, run(app.clone(), slot)).await {
                    Ok(Ok(())) => metrics::counter!("tx_sitter.job.completed", "job" => name).increment(1),
                    Ok(Err(error)) => {
                        tracing::warn!(job = name, key = %id, error = %error, "Scheduled job failed");
                        metrics::counter!("tx_sitter.job.failed", "job" => name, "reason" => "dependency_or_state").increment(1);
                    }
                    Err(_) => {
                        tracing::warn!(job = name, key = %id, "Scheduled job timed out");
                        metrics::counter!("tx_sitter.job.failed", "job" => name, "reason" => "timeout").increment(1);
                    }
                }
                metrics::gauge!("tx_sitter.job.duration_ms", "job" => name)
                    .set(started.elapsed().as_secs_f64() * 1_000.0);
                sqlx::query(
                    "UPDATE aws_job_runs SET completed_at = now(), lease_until = now() WHERE job_id = $1 AND lease_token = $2::uuid",
                ).bind(&id).bind(token.to_string()).execute(&app.db.pool).await
                    .wrap_err("Completing scheduled job")?;
            }
        }
    });
}

fn units(value: U256, decimals: u8) -> f64 {
    value.to_string().parse::<f64>().unwrap_or(f64::INFINITY)
        / 10f64.powi(i32::from(decimals))
}

async fn enqueue(
    app: &App,
    caller: &str,
    slot: i64,
    key: &str,
    request: &Submission,
    expected_nonce: u64,
) -> eyre::Result<()> {
    let id = format!("job:{caller}:{key}:{slot}");
    let config = app
        .config
        .aws_compatibility
        .as_ref()
        .expect("jobs are configured in AWS compatibility");
    app.db
        .submit_aws_job(
            caller,
            &id,
            request,
            &config.networks,
            key,
            expected_nonce,
        )
        .await?;
    Ok(())
}

async fn has_outstanding(
    app: &App,
    caller: &str,
    key: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM aws_submissions a
            LEFT JOIN sent_transactions s ON s.tx_id = a.tx_id
            WHERE a.caller_id = $1 AND a.job_key = $2 AND a.dropped_at IS NULL
              AND (s.status IS NULL OR s.status = 'pending')
        )
        "#,
    )
    .bind(caller)
    .bind(key)
    .fetch_one(&app.db.pool)
    .await
}
