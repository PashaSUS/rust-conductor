//! Schedules as Conductor's `/api/scheduler` shows them. They share their table
//! and their runs with the native `/api/schedule`.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::types::Json;

use super::WorkflowEngine;
use super::error::EngineError;
use super::scheduler::{ScheduleDetails, ScheduledRow, start_request, timing, timing_of_millis};
use super::search_query;
use crate::models::{BulkResponse, SearchResult};

fn db_error(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

fn not_found(name: &str) -> EngineError {
    EngineError::NotFound(format!("Schedule '{name}' not found"))
}

/// Conductor's `WorkflowSchedule`, as clients send it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSchedule {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cron_expression: Option<String>,
    #[serde(default)]
    cron_schedules: Option<Value>,
    #[serde(default)]
    zone_id: Option<String>,
    #[serde(default)]
    paused: Option<bool>,
    #[serde(default)]
    paused_reason: Option<String>,
    #[serde(default)]
    run_catchup_schedule_instances: Option<bool>,
    #[serde(default)]
    schedule_start_time: Option<i64>,
    #[serde(default)]
    schedule_end_time: Option<i64>,
    #[serde(default)]
    start_workflow_request: Option<Value>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
    #[serde(default)]
    updated_by: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleSearch {
    pub workflow_name: Option<String>,
    pub schedule_name: Option<String>,
    pub paused: Option<bool>,
    pub free_text: Option<String>,
    pub start: Option<usize>,
    pub size: Option<usize>,
    pub sort: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ExecutionRow {
    execution_id: String,
    schedule_name: String,
    scheduled_time: DateTime<Utc>,
    execution_time: DateTime<Utc>,
    workflow_name: String,
    workflow_id: Option<String>,
    state: String,
    reason: Option<String>,
    zone_id: Option<String>,
    start_workflow_request: Value,
}

fn without_nulls(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, v| !v.is_null());
    }
    value
}

/// The parts of a start request that a schedule shows.
fn shown_request(request: &Value) -> Result<Value, EngineError> {
    let parsed = start_request(request)?;
    let mut shown = json!({
        "name": parsed.name,
        "version": (parsed.version > 0).then_some(parsed.version),
        "input": if parsed.input.is_null() { json!({}) } else { parsed.input },
        "correlationId": parsed.correlation_id,
        "taskToDomain": parsed.task_to_domain,
        "priority": parsed.priority,
        "createdBy": parsed.created_by,
        "externalInputPayloadStoragePath": parsed.external_input_payload_storage_path,
    });
    if parsed.workflow_def.is_some() {
        shown["workflowDef"] = request["workflowDef"].clone();
    }
    Ok(without_nulls(shown))
}

impl From<ScheduledRow> for Value {
    fn from(row: ScheduledRow) -> Self {
        let details = row
            .definition
            .map(|d| d.0)
            .unwrap_or_else(|| ScheduleDetails {
                start_workflow_request: without_nulls(json!({
                    "name": row.workflow_name,
                    "version": (row.workflow_version > 0).then_some(row.workflow_version),
                    "input": row.workflow_input,
                    "priority": 0,
                    "taskToDomain": {},
                })),
                updated_time: row.created_on.timestamp_millis(),
                ..Default::default()
            });
        let mut shown = json!(details);
        shown["name"] = json!(row.schedule_id);
        shown["cronExpression"] =
            json!((!row.cron_expression.is_empty()).then_some(row.cron_expression));
        shown["zoneId"] = json!(row.timezone);
        shown["paused"] = json!(!row.enabled);
        shown["pausedReason"] = json!(row.paused_reason);
        shown["createTime"] = json!(row.created_on.timestamp_millis());
        without_nulls(shown)
    }
}

impl WorkflowEngine {
    /// Create a schedule, or replace the one with the same name.
    pub async fn save_workflow_schedule(
        &self,
        schedule: WorkflowSchedule,
    ) -> Result<Value, EngineError> {
        let invalid = |why: &str| EngineError::InvalidInput(why.to_string());
        let name = schedule.name.unwrap_or_default().trim().to_string();
        if name.is_empty() {
            return Err(invalid("A schedule needs a name"));
        }
        let request = schedule
            .start_workflow_request
            .ok_or_else(|| invalid("A schedule needs a startWorkflowRequest"))?;
        let request = shown_request(&request)?;
        let cron_schedules = match schedule.cron_schedules.filter(|c| !c.is_null()) {
            Some(crons) => serde_json::from_value(crons)
                .map_err(|e| EngineError::InvalidInput(format!("Invalid cronSchedules: {e}")))?,
            None => vec![],
        };
        let zone = schedule
            .zone_id
            .filter(|z| !z.trim().is_empty())
            .unwrap_or_else(|| "UTC".into());
        let cron = schedule.cron_expression.unwrap_or_default();
        let details = ScheduleDetails {
            cron_schedules,
            run_catchup_schedule_instances: schedule
                .run_catchup_schedule_instances
                .unwrap_or(false),
            schedule_start_time: schedule.schedule_start_time.filter(|ms| *ms > 0),
            schedule_end_time: schedule.schedule_end_time.filter(|ms| *ms > 0),
            description: schedule.description,
            created_by: schedule.created_by.unwrap_or_default(),
            updated_by: schedule.updated_by.unwrap_or_default(),
            updated_time: Utc::now().timestamp_millis(),
            start_workflow_request: request,
        };
        if cron.trim().is_empty() && details.cron_schedules.is_empty() {
            return Err(invalid(
                "A schedule needs a cronExpression or cronSchedules",
            ));
        }
        let next_run = timing(&cron, &zone, Some(&details)).next(Utc::now())?;
        let paused = schedule.paused.unwrap_or(false);
        let request = &details.start_workflow_request;
        let row: ScheduledRow = sqlx::query_as(
            "INSERT INTO scheduled_workflow (schedule_id, name, cron_expression, timezone, workflow_name, \
                 workflow_version, workflow_input, enabled, next_run_at, definition, paused_reason) \
             VALUES ($1, $1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (schedule_id) DO UPDATE SET \
                 name = $1, cron_expression = $2, timezone = $3, workflow_name = $4, workflow_version = $5, \
                 workflow_input = $6, enabled = $7, next_run_at = $8, definition = $9, paused_reason = $10, \
                 run_at = NULL, misfire_grace_seconds = NULL, retry_at = NULL, last_error = NULL, updated_on = NOW() \
             RETURNING *",
        )
        .bind(&name)
        .bind(&cron)
        .bind(&zone)
        .bind(request["name"].as_str().unwrap_or_default())
        .bind(request["version"].as_i64().unwrap_or(0) as i32)
        .bind(&request["input"])
        .bind(!paused)
        .bind(next_run)
        .bind(Json(&details))
        .bind(schedule.paused_reason.filter(|_| paused))
        .fetch_one(self.shards.primary())
        .await
        .map_err(db_error)?;
        self.schedule_changed.notify_one();
        Ok(row.into())
    }

    pub async fn get_workflow_schedule(&self, name: &str) -> Result<Value, EngineError> {
        let row = self.find_schedule(name).await?;
        row.map(Value::from).ok_or_else(|| not_found(name))
    }

    pub async fn pause_workflow_schedule(
        &self,
        name: &str,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        let row = self.find_schedule(name).await?;
        let row = row.ok_or_else(|| not_found(name))?;
        self.set_schedule_enabled(&row, false, reason).await
    }

    pub async fn resume_workflow_schedule(&self, name: &str) -> Result<(), EngineError> {
        let row = self.find_schedule(name).await?;
        let row = row.ok_or_else(|| not_found(name))?;
        self.set_schedule_enabled(&row, true, None).await
    }

    /// Pause or resume several schedules.
    pub async fn bulk_set_schedules(
        &self,
        names: &[String],
        paused: bool,
    ) -> Result<BulkResponse, EngineError> {
        let mut response = BulkResponse {
            bulk_error_results: Default::default(),
            bulk_successful_results: vec![],
        };
        for name in names {
            let result = if paused {
                self.pause_workflow_schedule(name, None).await
            } else {
                self.resume_workflow_schedule(name).await
            };
            match result {
                Ok(()) => response.bulk_successful_results.push(name.clone()),
                Err(e) => {
                    response
                        .bulk_error_results
                        .insert(name.clone(), e.to_string());
                }
            }
        }
        Ok(response)
    }

    pub async fn search_workflow_schedules(
        &self,
        search: &ScheduleSearch,
    ) -> Result<SearchResult<Value>, EngineError> {
        let text = search_query::free_text(search.free_text.as_deref());
        let rows: Vec<ScheduledRow> = sqlx::query_as(
            "SELECT * FROM scheduled_workflow \
             WHERE ($1::text IS NULL OR workflow_name = $1) AND ($2::text IS NULL OR schedule_id = $2) \
               AND ($3::bool IS NULL OR enabled <> $3) \
               AND ($4::text IS NULL OR strpos(lower(schedule_id || ' ' || workflow_name), lower($4)) > 0) \
             ORDER BY schedule_id",
        )
        .bind(search.workflow_name.as_deref().filter(|n| !n.is_empty()))
        .bind(search.schedule_name.as_deref().filter(|n| !n.is_empty()))
        .bind(search.paused)
        .bind(text)
        .fetch_all(self.shards.primary())
        .await
        .map_err(db_error)?;
        let mut found: Vec<Value> = rows.into_iter().map(Value::from).collect();
        if let Some((field, descending)) = search_query::sort_field(search.sort.as_deref()) {
            // Times are numbers, everything else compares as text.
            found.sort_by_cached_key(|s| {
                let value = &s[field];
                (value.as_i64(), value.as_str().map(str::to_string))
            });
            if descending {
                found.reverse();
            }
        }
        Ok(SearchResult {
            total_hits: found.len() as i64,
            results: found
                .into_iter()
                .skip(search.start.unwrap_or(0))
                .take(search.size.unwrap_or(100))
                .collect(),
            next_cursor: None,
        })
    }

    /// The runs of the last days, newest first unless sorted otherwise.
    pub async fn search_schedule_executions(
        &self,
        query: Option<&str>,
        text: Option<&str>,
        sort: Option<&str>,
        start: i64,
        size: i64,
    ) -> Result<SearchResult<Value>, EngineError> {
        // Safe as SQL: the conditions hold no unescaped quotes from outside, and
        // the order is one of a few column names.
        let conditions = format!(
            "WHERE ($1::text IS NULL OR strpos(lower(concat_ws(' ', schedule_name, workflow_name, workflow_id, execution_id)), lower($1)) > 0){}",
            search_query::execution_conditions(query)?
        );
        let order = search_query::execution_order(sort)?;
        let direction = if order.descending { "DESC" } else { "ASC" };
        let order = format!("{} {direction}", order.column);
        let text = search_query::free_text(text);
        let db = self.shards.primary();
        let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM schedule_execution {conditions}"
        )))
        .bind(text)
        .fetch_one(db)
        .await
        .map_err(db_error)?;
        let rows: Vec<ExecutionRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT * FROM schedule_execution {conditions} ORDER BY {order} OFFSET $2 LIMIT $3"
        )))
        .bind(text)
        .bind(start.max(0))
        .bind(size.max(0))
        .fetch_all(db)
        .await
        .map_err(db_error)?;
        let results = rows.into_iter().map(|r| {
            without_nulls(json!({
                "executionId": r.execution_id,
                "scheduleName": r.schedule_name,
                "scheduledTime": r.scheduled_time.timestamp_millis(),
                "executionTime": r.execution_time.timestamp_millis(),
                "workflowName": r.workflow_name,
                "workflowId": r.workflow_id,
                "state": r.state,
                "reason": r.reason,
                "zoneId": r.zone_id,
                "startWorkflowRequest": without_nulls(r.start_workflow_request),
            }))
        });
        Ok(SearchResult {
            total_hits: total,
            results: results.collect(),
            next_cursor: None,
        })
    }

    /// The next times a cron expression in UTC matches, in epoch milliseconds.
    pub fn next_few_schedules(
        cron: &str,
        from: Option<i64>,
        until: Option<i64>,
        limit: usize,
    ) -> Result<Vec<i64>, EngineError> {
        let bounds = ScheduleDetails {
            schedule_end_time: until,
            ..Default::default()
        };
        let timing = timing(cron, "UTC", Some(&bounds));
        let mut after = timing_of_millis(from).unwrap_or_else(Utc::now);
        let mut times = vec![];
        while times.len() < limit.min(100) {
            let Some(next) = timing.next(after)? else {
                break;
            };
            times.push(next.timestamp_millis());
            after = next;
        }
        Ok(times)
    }

    /// Stop or continue all schedules. Those missed in between run once.
    pub async fn set_scheduler_paused(&self, paused: bool) -> Result<(), EngineError> {
        sqlx::query(
            "INSERT INTO config (key, value) VALUES ('schedulerPaused', $1) \
             ON CONFLICT (key) DO UPDATE SET value = $1",
        )
        .bind(json!(paused))
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;
        self.schedule_changed.notify_one();
        Ok(())
    }

    /// Look for due schedules right away.
    pub fn wake_scheduler(&self) {
        self.schedule_changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_times_follow_each_other_up_to_the_end() {
        let from = 1_900_000_000_000;
        let next = |until, limit| {
            WorkflowEngine::next_few_schedules("0 0 5 * * ?", Some(from), until, limit).unwrap()
        };
        let times: Vec<i64> = next(None, 3).iter().map(|t| (t - from) / 1000).collect();
        assert_eq!(times, [40400, 126800, 213200]);
        assert_eq!(next(Some(from + 130_000_000), 5).len(), 2);
        assert!(WorkflowEngine::next_few_schedules("zz", None, None, 1).is_err());
    }

    #[test]
    fn a_request_needs_a_workflow_and_shows_defaults() {
        assert_eq!(
            shown_request(&json!({ "name": "w" })).unwrap(),
            json!({ "name": "w", "input": {}, "priority": 0, "taskToDomain": {} })
        );
        assert!(shown_request(&json!({})).is_err());
        assert!(shown_request(&json!({ "name": " " })).is_err());
    }
}
