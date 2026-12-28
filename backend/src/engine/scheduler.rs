use std::str::FromStr;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use croner::Cron;
use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;
use crate::models::*;

/// Longest sleep between checks, so new or edited schedules are noticed quickly.
const MAX_IDLE_MS: i64 = 5_000;
/// Wait before retrying a schedule whose workflow could not be started.
const RETRY_SECS: i64 = 60;

/// Row type for scheduled_workflow queries.
#[derive(sqlx::FromRow)]
struct ScheduledRow {
    schedule_id: String,
    name: String,
    cron_expression: String,
    run_at: Option<DateTime<Utc>>,
    timezone: String,
    misfire_grace_seconds: Option<i64>,
    workflow_name: String,
    workflow_version: i32,
    workflow_input: Value,
    enabled: bool,
    last_run_at: Option<DateTime<Utc>>,
    next_run_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

impl From<ScheduledRow> for ScheduledWorkflow {
    fn from(r: ScheduledRow) -> Self {
        Self {
            schedule_id: r.schedule_id,
            name: r.name,
            cron_expression: r.cron_expression,
            run_at: r.run_at.map(|t| t.timestamp_millis()),
            timezone: r.timezone,
            misfire_grace_seconds: r.misfire_grace_seconds,
            workflow_name: r.workflow_name,
            workflow_version: r.workflow_version,
            workflow_input: r.workflow_input,
            enabled: r.enabled,
            last_run_at: r.last_run_at.map(|t| t.timestamp_millis()),
            next_run_at: r.next_run_at.map(|t| t.timestamp_millis()),
            last_error: r.last_error,
        }
    }
}

fn db_error(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

/// Next occurrence of a 5-field cron expression strictly after `after`.
fn next_cron_run(
    expression: &str,
    timezone: &str,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, EngineError> {
    if expression.split_whitespace().count() != 5 {
        return Err(EngineError::InvalidInput(format!(
            "Invalid cron expression (need 5 fields): {expression}"
        )));
    }
    let tz = Tz::from_str(timezone)
        .map_err(|_| EngineError::InvalidInput(format!("Unknown timezone: {timezone}")))?;
    Cron::from_str(expression)
        .and_then(|cron| cron.find_next_occurrence(&after.with_timezone(&tz), false))
        .map(|next| next.with_timezone(&Utc))
        .map_err(|e| {
            EngineError::InvalidInput(format!("Invalid cron expression '{expression}': {e}"))
        })
}

/// The id of the workflow for one occurrence. Deriving it makes starting the same
/// occurrence twice impossible, whichever replica or retry gets there.
fn occurrence_id(schedule_id: &str, scheduled: DateTime<Utc>) -> String {
    let key = format!(
        "rust-conductor/schedule/{schedule_id}/{}",
        scheduled.timestamp_millis()
    );
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
}

fn too_late(scheduled: DateTime<Utc>, now: DateTime<Utc>, grace_seconds: Option<i64>) -> bool {
    grace_seconds.is_some_and(|grace| (now - scheduled).num_seconds() > grace)
}

impl WorkflowEngine {
    /// Create a schedule, or update the one with the same id.
    pub async fn create_schedule(
        &self,
        sched: &ScheduledWorkflow,
    ) -> Result<ScheduledWorkflow, EngineError> {
        let id = if sched.schedule_id.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            sched.schedule_id.clone()
        };
        if sched.misfire_grace_seconds.is_some_and(|grace| grace < 0) {
            return Err(EngineError::InvalidInput(
                "misfireGraceSeconds cannot be negative".into(),
            ));
        }
        let run_at = sched
            .run_at
            .map(|ms| {
                DateTime::<Utc>::from_timestamp_millis(ms)
                    .ok_or_else(|| EngineError::InvalidInput(format!("Invalid runAt: {ms}")))
            })
            .transpose()?;

        let existing = match self.get_schedule(&id).await {
            Ok(existing) => Some(existing),
            Err(EngineError::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        let mut enabled = sched.enabled;
        let next_run = match (run_at, sched.cron_expression.is_empty()) {
            (Some(at), true) => {
                // Re-posting a one-time schedule that already ran must not run it again.
                let done = existing
                    .as_ref()
                    .is_some_and(|e| e.run_at == sched.run_at && e.next_run_at.is_none());
                enabled = enabled && !done;
                (!done).then_some(at)
            }
            (None, false) => Some(next_cron_run(
                &sched.cron_expression,
                &sched.timezone,
                Utc::now(),
            )?),
            _ => {
                return Err(EngineError::InvalidInput(
                    "Set exactly one of cronExpression or runAt".into(),
                ));
            }
        };

        sqlx::query(
            "INSERT INTO scheduled_workflow (schedule_id, name, cron_expression, timezone, workflow_name, workflow_version, workflow_input, enabled, next_run_at, run_at, misfire_grace_seconds)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (schedule_id) DO UPDATE SET
                name = $2, cron_expression = $3, timezone = $4, workflow_name = $5,
                workflow_version = $6, workflow_input = $7, enabled = $8,
                next_run_at = $9, run_at = $10, misfire_grace_seconds = $11,
                retry_at = NULL, last_error = NULL, updated_on = NOW()",
        )
        .bind(&id)
        .bind(&sched.name)
        .bind(&sched.cron_expression)
        .bind(&sched.timezone)
        .bind(&sched.workflow_name)
        .bind(sched.workflow_version)
        .bind(&sched.workflow_input)
        .bind(enabled)
        .bind(next_run)
        .bind(run_at)
        .bind(sched.misfire_grace_seconds)
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;

        self.get_schedule(&id).await
    }

    pub async fn list_schedules(&self) -> Result<Vec<ScheduledWorkflow>, EngineError> {
        let rows =
            sqlx::query_as::<_, ScheduledRow>("SELECT * FROM scheduled_workflow ORDER BY name")
                .fetch_all(self.shards.primary())
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;

        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_schedule(&self, schedule_id: &str) -> Result<ScheduledWorkflow, EngineError> {
        let row = sqlx::query_as::<_, ScheduledRow>(
            "SELECT * FROM scheduled_workflow WHERE schedule_id = $1",
        )
        .bind(schedule_id)
        .fetch_optional(self.shards.primary())
        .await
        .map_err(|e| EngineError::Database(e.to_string()))?
        .ok_or_else(|| EngineError::NotFound(format!("Schedule not found: {schedule_id}")))?;

        Ok(row.into())
    }

    pub async fn delete_schedule(&self, schedule_id: &str) -> Result<(), EngineError> {
        let result = sqlx::query("DELETE FROM scheduled_workflow WHERE schedule_id = $1")
            .bind(schedule_id)
            .execute(self.shards.primary())
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;

        if result.rows_affected() == 0 {
            return Err(EngineError::NotFound(format!(
                "Schedule not found: {schedule_id}"
            )));
        }
        Ok(())
    }

    /// Enabling a cron schedule continues from now; it does not replay what it missed.
    pub async fn toggle_schedule(
        &self,
        schedule_id: &str,
        enabled: bool,
    ) -> Result<(), EngineError> {
        let sched = self.get_schedule(schedule_id).await?;
        let mut next_run = sched
            .next_run_at
            .and_then(DateTime::<Utc>::from_timestamp_millis);
        if enabled && !sched.enabled {
            if sched.run_at.is_none() {
                next_run = Some(next_cron_run(
                    &sched.cron_expression,
                    &sched.timezone,
                    Utc::now(),
                )?);
            } else if next_run.is_none() {
                return Err(EngineError::InvalidState(
                    "This one-time schedule has finished. Set a new runAt to use it again".into(),
                ));
            }
        }
        sqlx::query(
            "UPDATE scheduled_workflow SET enabled = $2, next_run_at = $3, retry_at = NULL, updated_on = NOW() WHERE schedule_id = $1",
        )
        .bind(schedule_id)
        .bind(enabled)
        .bind(next_run)
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;
        Ok(())
    }

    /// Start every due schedule. Safe to call from several replicas at once.
    pub async fn run_due_schedules(&self) -> Result<u64, EngineError> {
        let mut started = 0;
        while let Some(ran) = self.run_next_due().await? {
            started += u64::from(ran);
        }
        Ok(started)
    }

    /// Handle one due schedule. `None` = nothing is due, `Some(true)` = a workflow
    /// was started.
    async fn run_next_due(&self) -> Result<Option<bool>, EngineError> {
        // The row stays locked until its next run is saved, so other replicas skip it.
        let mut tx = self.shards.primary().begin().await.map_err(db_error)?;
        let due: Option<ScheduledRow> = sqlx::query_as(
            "SELECT * FROM scheduled_workflow
             WHERE enabled = TRUE AND next_run_at <= NOW() AND (retry_at IS NULL OR retry_at <= NOW())
             ORDER BY next_run_at LIMIT 1 FOR UPDATE SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        let Some(sched) = due else {
            return Ok(None);
        };
        let Some(scheduled) = sched.next_run_at else {
            return Ok(None);
        };

        let now = Utc::now();
        let one_time = sched.run_at.is_some();
        let next = if one_time {
            Ok(None)
        } else {
            next_cron_run(&sched.cron_expression, &sched.timezone, now).map(Some)
        };

        let mut ran = false;
        let mut retry_at = None;
        let mut error = None;
        if too_late(scheduled, now, sched.misfire_grace_seconds) {
            error = Some(format!(
                "Skipped the run planned for {}: too late to start",
                scheduled.to_rfc3339()
            ));
        } else if let Err(e) = self.start_scheduled(&sched, scheduled).await {
            // Keep this occurrence and try again, unless the next one comes first.
            let retry = now + Duration::seconds(RETRY_SECS);
            if one_time || matches!(&next, Ok(Some(next)) if retry < *next) {
                retry_at = Some(retry);
            }
            error = Some(e.to_string());
        } else {
            ran = true;
        }

        let next_run = match (retry_at, next) {
            (Some(_), _) => Some(scheduled),
            (None, Ok(next)) => next,
            (None, Err(e)) => {
                error = Some(e.to_string());
                None
            }
        };
        if let Some(error) = &error {
            tracing::error!(schedule_id = %sched.schedule_id, error = %error, "Schedule did not run");
        }
        sqlx::query(
            "UPDATE scheduled_workflow SET
                last_run_at = CASE WHEN $2 THEN $3 ELSE last_run_at END,
                next_run_at = $4, retry_at = $5, last_error = $6,
                enabled = $4 IS NOT NULL, updated_on = NOW()
             WHERE schedule_id = $1",
        )
        .bind(&sched.schedule_id)
        .bind(ran)
        .bind(now)
        .bind(next_run)
        .bind(retry_at)
        .bind(&error)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(Some(ran))
    }

    async fn start_scheduled(
        &self,
        sched: &ScheduledRow,
        scheduled: DateTime<Utc>,
    ) -> Result<(), EngineError> {
        let mut input = sched.workflow_input.clone();
        if let Some(fields) = input.as_object_mut() {
            fields.insert(
                "_schedule".into(),
                serde_json::json!({
                    "scheduleId": sched.schedule_id,
                    "scheduledTime": scheduled.timestamp_millis(),
                }),
            );
        }
        let req = StartWorkflowRequest {
            name: sched.workflow_name.clone(),
            version: sched.workflow_version,
            input,
            correlation_id: Some(format!("schedule:{}", sched.schedule_id)),
            priority: 0,
            task_to_domain: Default::default(),
            workflow_def: None,
            external_input_payload_storage_path: None,
            created_by: Some(format!("scheduler:{}", sched.name)),
            idempotency_key: None,
            idempotency_strategy: None,
            tags: vec![],
            parent_workflow_id: None,
            parent_workflow_task_id: None,
        };
        let id = occurrence_id(&sched.schedule_id, scheduled);
        let workflow_id = self.start_workflow_with_id(&req, id).await?;
        tracing::info!(
            schedule_id = %sched.schedule_id,
            workflow_id = %workflow_id,
            late_ms = (Utc::now() - scheduled).num_milliseconds(),
            "Scheduled workflow started"
        );
        Ok(())
    }

    /// Background loop that sleeps until the next schedule is due.
    pub fn start_scheduler(engine: std::sync::Arc<Self>) {
        tokio::spawn(async move {
            loop {
                if let Err(e) = engine.run_due_schedules().await {
                    tracing::error!(error = %e, "Scheduler check failed");
                }
                let next: Result<Option<DateTime<Utc>>, _> = sqlx::query_scalar(
                    "SELECT MIN(GREATEST(next_run_at, retry_at)) FROM scheduled_workflow WHERE enabled = TRUE",
                )
                .fetch_one(engine.shards.primary())
                .await;
                let wait = match next {
                    Ok(Some(next)) => (next - Utc::now())
                        .num_milliseconds()
                        .clamp(100, MAX_IDLE_MS),
                    _ => MAX_IDLE_MS,
                };
                tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn next(cron: &str, tz: &str, after: &str) -> DateTime<Utc> {
        next_cron_run(cron, tz, at(after)).unwrap()
    }

    #[test]
    fn supports_wildcards_steps_lists_and_ranges() {
        let from = "2027-01-01T10:07:30Z"; // a Friday
        assert_eq!(next("* * * * *", "UTC", from), at("2027-01-01T10:08:00Z"));
        assert_eq!(
            next("*/15 * * * *", "UTC", from),
            at("2027-01-01T10:15:00Z")
        );
        assert_eq!(
            next("5,40 * * * *", "UTC", from),
            at("2027-01-01T10:40:00Z")
        );
        assert_eq!(
            next("0 9-17/4 * * *", "UTC", from),
            at("2027-01-01T13:00:00Z")
        );
        assert_eq!(next("0 0 * * 1", "UTC", from), at("2027-01-04T00:00:00Z"));
    }

    #[test]
    fn finds_runs_more_than_two_days_away() {
        let from = "2027-01-02T00:00:00Z";
        assert_eq!(next("0 0 1 * *", "UTC", from), at("2027-02-01T00:00:00Z"));
        assert_eq!(next("0 0 29 2 *", "UTC", from), at("2028-02-29T00:00:00Z"));
    }

    #[test]
    fn evaluates_in_the_schedule_timezone_across_dst() {
        let tz = "Europe/Belgrade";
        assert_eq!(
            next("0 9 * * *", tz, "2027-01-10T12:00:00Z"),
            at("2027-01-11T08:00:00Z")
        );
        assert_eq!(
            next("0 9 * * *", tz, "2027-07-10T12:00:00Z"),
            at("2027-07-11T07:00:00Z")
        );
    }

    #[test]
    fn the_occurrence_itself_is_excluded() {
        let run = next("0 0 * * *", "UTC", "2027-01-01T00:00:00Z");
        assert_eq!(run, at("2027-01-02T00:00:00Z"));
    }

    #[test]
    fn rejects_bad_expressions_and_timezones() {
        for (cron, tz) in [
            ("* * * *", "UTC"),
            ("* * * * * *", "UTC"),
            ("abc 0 * * *", "UTC"),
            ("*/0 * * * *", "UTC"),
            ("61 * * * *", "UTC"),
            ("0 0 30 2 *", "UTC"),
            ("0 0 * * *", "Mars/Olympus"),
        ] {
            let result = next_cron_run(cron, tz, at("2027-01-01T00:00:00Z"));
            assert!(
                matches!(result, Err(EngineError::InvalidInput(_))),
                "{cron} {tz}"
            );
        }
    }

    #[test]
    fn occurrence_ids_are_stable_and_distinct() {
        let (a, b) = (at("2027-01-01T00:00:00Z"), at("2027-01-02T00:00:00Z"));
        assert_eq!(occurrence_id("x", a), occurrence_id("x", a));
        assert_ne!(occurrence_id("x", a), occurrence_id("x", b));
        assert_ne!(occurrence_id("x", a), occurrence_id("y", a));
    }

    #[test]
    fn grace_only_applies_when_set() {
        let (planned, now) = (at("2027-01-01T00:00:00Z"), at("2027-01-01T00:10:00Z"));
        assert!(!too_late(planned, now, None));
        assert!(!too_late(planned, now, Some(600)));
        assert!(too_late(planned, now, Some(599)));
    }
}
