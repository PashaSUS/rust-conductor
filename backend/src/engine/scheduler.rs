use std::str::FromStr;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use croner::parser::{CronParser, Seconds};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;
use crate::models::*;

/// Longest sleep between checks, so new or edited schedules are noticed quickly.
const MAX_IDLE_MS: i64 = 5_000;
/// Time between removals of old records.
const PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);
/// Wait before retrying a schedule whose workflow could not be started.
const RETRY_SECS: i64 = 60;

/// Row type for scheduled_workflow queries.
#[derive(sqlx::FromRow)]
pub(crate) struct ScheduledRow {
    pub(crate) schedule_id: String,
    name: String,
    pub(crate) cron_expression: String,
    run_at: Option<DateTime<Utc>>,
    pub(crate) timezone: String,
    misfire_grace_seconds: Option<i64>,
    pub(crate) workflow_name: String,
    pub(crate) workflow_version: i32,
    pub(crate) workflow_input: Value,
    pub(crate) enabled: bool,
    last_run_at: Option<DateTime<Utc>>,
    next_run_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
    /// Set on schedules saved through Conductor's API: what only that API has.
    pub(crate) definition: Option<sqlx::types::Json<ScheduleDetails>>,
    pub(crate) paused_reason: Option<String>,
    pub(crate) created_on: DateTime<Utc>,
}

/// The parts of a Conductor `WorkflowSchedule` without a column of their own.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ScheduleDetails {
    pub cron_schedules: Vec<CronSchedule>,
    pub run_catchup_schedule_instances: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_end_time: Option<i64>,
    pub start_workflow_request: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_by: String,
    pub updated_by: String,
    pub updated_time: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CronSchedule {
    pub cron_expression: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone_id: Option<String>,
}

/// When a schedule runs: at every time of any of its crons, between two bounds.
pub(crate) struct Timing<'a> {
    crons: Vec<(&'a str, &'a str)>,
    from: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
}

impl Timing<'_> {
    /// The first run after `after`, or `None` when the schedule is over.
    pub(crate) fn next(&self, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, EngineError> {
        // A run at the start itself counts.
        let after = match self.from {
            Some(from) => after.max(from - Duration::milliseconds(1)),
            None => after,
        };
        let mut first: Option<DateTime<Utc>> = None;
        for (cron, zone) in &self.crons {
            let next = next_cron_run(cron, zone, after)?;
            first = Some(first.map_or(next, |f| f.min(next)));
        }
        Ok(first.filter(|next| self.until.is_none_or(|until| *next <= until)))
    }
}

impl ScheduledRow {
    fn timing(&self) -> Timing<'_> {
        timing(
            &self.cron_expression,
            &self.timezone,
            self.definition.as_deref(),
        )
    }

    /// The cron expressions with their time zones, for the workflow's input.
    fn describe_crons(&self) -> String {
        let crons = self.timing().crons;
        let crons: Vec<String> = crons.iter().map(|(c, z)| format!("{c} {z}")).collect();
        crons.join(", ")
    }
}

pub(crate) fn timing_of_millis(ms: Option<i64>) -> Option<DateTime<Utc>> {
    ms.filter(|ms| *ms > 0)
        .and_then(DateTime::<Utc>::from_timestamp_millis)
}

pub(crate) fn timing<'a>(
    cron: &'a str,
    zone: &'a str,
    details: Option<&'a ScheduleDetails>,
) -> Timing<'a> {
    let mut crons = vec![];
    if !cron.trim().is_empty() {
        crons.push((cron, zone));
    }
    if let Some(details) = details {
        crons.extend(details.cron_schedules.iter().map(|c| {
            let own = c.zone_id.as_deref().filter(|z| !z.trim().is_empty());
            (c.cron_expression.as_str(), own.unwrap_or(zone))
        }));
    }
    Timing {
        crons,
        from: timing_of_millis(details.and_then(|d| d.schedule_start_time)),
        until: timing_of_millis(details.and_then(|d| d.schedule_end_time)),
    }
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

/// Next time of a cron expression strictly after `after`.
///
/// With five fields it is a standard cron expression. With six, the first is for
/// seconds and, as in Conductor, a day must match both the day of the month and
/// the day of the week.
pub(crate) fn next_cron_run(
    expression: &str,
    timezone: &str,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, EngineError> {
    let invalid = |why: &str| {
        EngineError::InvalidInput(format!("Invalid cron expression '{expression}': {why}"))
    };
    let fields: Vec<&str> = expression.split_whitespace().collect();
    let with_seconds = match fields.len() {
        5 => false,
        6 => true,
        _ => return Err(invalid("need 5 or 6 fields")),
    };
    let tz = Tz::from_str(timezone)
        .map_err(|_| EngineError::InvalidInput(format!("Unknown timezone: {timezone}")))?;
    // `?` means "any" in the two day fields.
    let fields: Vec<&str> = fields
        .iter()
        .map(|field| if *field == "?" { "*" } else { field })
        .collect();
    CronParser::builder()
        .seconds(Seconds::Optional)
        .dom_and_dow(with_seconds)
        .sloppy_ranges(with_seconds)
        .build()
        .parse(&fields.join(" "))
        .and_then(|cron| cron.find_next_occurrence(&after.with_timezone(&tz), false))
        .map(|next| next.with_timezone(&Utc))
        .map_err(|e| invalid(&e.to_string()))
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

/// The request of a Conductor schedule. It names the workflow to start.
pub(crate) fn start_request(request: &Value) -> Result<StartWorkflowRequest, EngineError> {
    let request: StartWorkflowRequest = serde_json::from_value(request.clone())
        .map_err(|e| EngineError::InvalidInput(format!("Invalid startWorkflowRequest: {e}")))?;
    if request.name.trim().is_empty() && request.workflow_def.is_none() {
        return Err(EngineError::InvalidInput(
            "startWorkflowRequest needs the name of a workflow".into(),
        ));
    }
    Ok(request)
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
                retry_at = NULL, last_error = NULL, updated_on = NOW(), definition = NULL, paused_reason = NULL",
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
        self.schedule_changed.notify_one();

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
        let sched = self
            .find_schedule(schedule_id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("Schedule not found: {schedule_id}")))?;
        self.set_schedule_enabled(&sched, enabled, None).await
    }

    pub(crate) async fn find_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<ScheduledRow>, EngineError> {
        sqlx::query_as("SELECT * FROM scheduled_workflow WHERE schedule_id = $1")
            .bind(schedule_id)
            .fetch_optional(self.shards.primary())
            .await
            .map_err(db_error)
    }

    pub(crate) async fn set_schedule_enabled(
        &self,
        sched: &ScheduledRow,
        enabled: bool,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        let mut next_run = sched.next_run_at;
        if enabled && !sched.enabled {
            if sched.run_at.is_none() {
                next_run = sched.timing().next(Utc::now())?;
            } else if next_run.is_none() {
                return Err(EngineError::InvalidState(
                    "This one-time schedule has finished. Set a new runAt to use it again".into(),
                ));
            }
        }
        sqlx::query(
            "UPDATE scheduled_workflow SET enabled = $2, next_run_at = $3, retry_at = NULL, paused_reason = $4, updated_on = NOW() WHERE schedule_id = $1",
        )
        .bind(&sched.schedule_id)
        .bind(enabled)
        .bind(next_run)
        .bind(reason)
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;
        self.schedule_changed.notify_one();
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
               AND NOT EXISTS (SELECT 1 FROM config WHERE key = 'schedulerPaused' AND value = 'true'::jsonb)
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
            // Runs that were missed are made up for only when asked to.
            let catch_up = sched
                .definition
                .as_ref()
                .is_some_and(|d| d.run_catchup_schedule_instances);
            sched.timing().next(if catch_up { scheduled } else { now })
        };

        let mut ran = false;
        let mut retry_at = None;
        let mut error = None;
        if too_late(scheduled, now, sched.misfire_grace_seconds) {
            error = Some(format!(
                "Skipped the run planned for {}: too late to start",
                scheduled.to_rfc3339()
            ));
        } else if let Err(e) = self.start_scheduled(&sched, scheduled, now, &mut tx).await {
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
                enabled = $4 IS NOT NULL OR definition IS NOT NULL, updated_on = NOW()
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

    /// Start the workflow for one occurrence and record the attempt.
    async fn start_scheduled(
        &self,
        sched: &ScheduledRow,
        scheduled: DateTime<Utc>,
        now: DateTime<Utc>,
        tx: &mut sqlx::PgTransaction<'_>,
    ) -> Result<(), EngineError> {
        let workflow_id = occurrence_id(&sched.schedule_id, scheduled);
        // A repeated attempt updates the record of the first.
        let execution_id = occurrence_id(&format!("{}/execution", sched.schedule_id), scheduled);
        let (planned_ms, now_ms) = (scheduled.timestamp_millis(), now.timestamp_millis());

        let (mut req, extra) = match &sched.definition {
            Some(details) => (
                start_request(&details.start_workflow_request)?,
                json!({
                    "_startedByScheduler": sched.name,
                    "_scheduledTime": planned_ms,
                    "_executedTime": now_ms,
                    "_executionId": execution_id,
                    "_schedulerCron": sched.describe_crons(),
                }),
            ),
            None => (
                StartWorkflowRequest {
                    name: sched.workflow_name.clone(),
                    version: sched.workflow_version,
                    input: sched.workflow_input.clone(),
                    correlation_id: Some(format!("schedule:{}", sched.schedule_id)),
                    created_by: Some(format!("scheduler:{}", sched.name)),
                    ..Default::default()
                },
                json!({ "_schedule": { "scheduleId": sched.schedule_id, "scheduledTime": planned_ms } }),
            ),
        };
        let shown = json!({
            "name": req.name, "version": req.version, "input": req.input, "priority": req.priority,
            "correlationId": req.correlation_id, "taskToDomain": req.task_to_domain,
        });
        if req.input.is_null() {
            req.input = json!({});
        }
        if let (Value::Object(input), Value::Object(extra)) = (&mut req.input, extra) {
            input.extend(extra);
        }

        let started = self.start_workflow_with_id(&req, workflow_id.clone()).await;
        sqlx::query(
            "INSERT INTO schedule_execution (execution_id, schedule_name, scheduled_time, execution_time, \
                 workflow_name, workflow_id, state, reason, zone_id, start_workflow_request) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (execution_id) DO UPDATE SET execution_time = $4, workflow_id = $6, state = $7, reason = $8",
        )
        .bind(&execution_id)
        .bind(&sched.name)
        .bind(scheduled)
        .bind(now)
        .bind(&req.name)
        .bind(started.is_ok().then_some(&workflow_id))
        .bind(if started.is_ok() { "EXECUTED" } else { "FAILED" })
        .bind(started.as_ref().err().map(ToString::to_string))
        .bind(&sched.timezone)
        .bind(&shown)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
        started?;
        tracing::info!(
            schedule_id = %sched.schedule_id,
            workflow_id = %workflow_id,
            late_ms = (Utc::now() - scheduled).num_milliseconds(),
            "Scheduled workflow started"
        );
        Ok(())
    }

    /// Forget old executions and uploaded payloads.
    async fn prune_records(&self) -> Result<(), EngineError> {
        sqlx::query(
            "DELETE FROM schedule_execution WHERE execution_time < NOW() - INTERVAL '7 days'",
        )
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;
        self.prune_payloads().await
    }

    /// Background loop that sleeps until the next schedule is due.
    pub fn start_scheduler(engine: std::sync::Arc<Self>) {
        tokio::spawn(async move {
            let mut pruned: Option<std::time::Instant> = None;
            loop {
                if pruned.is_none_or(|at| at.elapsed() > PRUNE_INTERVAL) {
                    pruned = Some(std::time::Instant::now());
                    if let Err(e) = engine.prune_records().await {
                        tracing::error!(error = %e, "Could not remove old schedule records");
                    }
                }
                if let Err(e) = engine.run_due_schedules().await {
                    tracing::error!(error = %e, "Scheduler check failed");
                }
                let next: Result<Option<DateTime<Utc>>, _> = sqlx::query_scalar(
                    "SELECT MIN(GREATEST(next_run_at, retry_at)) FROM scheduled_workflow WHERE enabled = TRUE \
                       AND NOT EXISTS (SELECT 1 FROM config WHERE key = 'schedulerPaused' AND value = 'true'::jsonb)",
                )
                .fetch_one(engine.shards.primary())
                .await;
                let wait = match next {
                    Ok(Some(next)) => (next - Utc::now())
                        .num_milliseconds()
                        .clamp(20, MAX_IDLE_MS),
                    _ => MAX_IDLE_MS,
                };
                let wait = std::time::Duration::from_millis(wait as u64);
                // A change made on this replica counts at once, on others after a while.
                let _ = tokio::time::timeout(wait, engine.schedule_changed.notified()).await;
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

    /// Every expected time is what Conductor's `nextFewSchedules` answers.
    #[test]
    fn six_fields_work_as_in_conductor() {
        let from = "2030-03-17T17:46:40Z"; // a Sunday
        for (cron, expected) in [
            ("0 0 0 ? * 2", 1900108800),
            ("0 0 0 * * MON", 1900022400),
            ("0 0 0 * * 0", 1900540800),
            ("0 0 0 1 * 2", 1917043200),
            ("0 0 0 L * ?", 1901145600),
            ("0 0/15 * * * ?", 1900000800),
        ] {
            assert_eq!(next(cron, "UTC", from).timestamp(), expected, "{cron}");
        }
        assert_eq!(
            next("*/20 * * * * *", "UTC", "2027-01-01T00:00:05Z"),
            at("2027-01-01T00:00:20Z")
        );
    }

    #[test]
    fn several_crons_and_bounds_are_combined() {
        let details = ScheduleDetails {
            cron_schedules: vec![CronSchedule {
                cron_expression: "0 0 3 * * *".into(),
                zone_id: Some("Europe/Belgrade".into()),
            }],
            schedule_start_time: Some(at("2027-01-05T05:00:00Z").timestamp_millis()),
            schedule_end_time: Some(at("2027-01-06T02:00:00Z").timestamp_millis()),
            ..Default::default()
        };
        let timing = timing("0 0 5 * * *", "UTC", Some(&details));
        // The start itself counts, then the earliest of both, then it is over.
        let first = timing.next(at("2027-01-01T00:00:00Z")).unwrap().unwrap();
        assert_eq!(first, at("2027-01-05T05:00:00Z"));
        let second = timing.next(first).unwrap().unwrap();
        assert_eq!(second, at("2027-01-06T02:00:00Z"));
        assert_eq!(timing.next(second).unwrap(), None);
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
            ("* * * * * * *", "UTC"),
            ("61 * * * * *", "UTC"),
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
