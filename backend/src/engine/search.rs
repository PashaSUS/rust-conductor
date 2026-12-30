//! Searches for workflows and tasks on all shards.

use std::cmp::Ordering;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::try_join_all;
use serde_json::{Value, json};
use sqlx::postgres::PgRow;

use super::WorkflowEngine;
use super::error::EngineError;
use super::rows::{TaskSummaryRow, WorkflowSummaryRow};
use super::search_query::{self, Order};
use super::workflow_ops::{base64_decode, base64_encode};
use crate::models::*;
use crate::store::postgres::DbPool;

#[derive(Default)]
pub struct WorkflowSearch<'a> {
    pub status: Option<&'a str>,
    pub name: Option<&'a str>,
    pub free_text: Option<&'a str>,
    pub query: Option<&'a str>,
    /// `free_text` and `query` are about tasks; the workflows of these are found.
    pub by_tasks: bool,
    pub tags: Option<&'a [String]>,
    pub root_only: bool,
    pub start: i64,
    pub size: i64,
    pub sort: Option<&'a str>,
    pub cursor: Option<&'a str>,
}

#[derive(Default)]
pub struct TaskSearch<'a> {
    pub workflow_id: Option<&'a str>,
    pub task_type: Option<&'a str>,
    pub status: Option<&'a str>,
    pub free_text: Option<&'a str>,
    pub query: Option<&'a str>,
    pub start: i64,
    pub size: i64,
    pub sort: Option<&'a str>,
}

/// A row and the value it is sorted by.
trait Sorted {
    fn key(&self) -> (&Value, &str);
}

impl Sorted for WorkflowSummaryRow {
    fn key(&self) -> (&Value, &str) {
        (&self.sort_key, &self.workflow_id)
    }
}

impl Sorted for TaskSummaryRow {
    fn key(&self) -> (&Value, &str) {
        (&self.sort_key, &self.task_id)
    }
}

/// The order Postgres uses: NULL is the greatest value.
fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Number(a), Value::Number(b)) => a.as_i64().cmp(&b.as_i64()),
        (a, b) => a.as_str().cmp(&b.as_str()),
    }
}

/// Times in search results are written like this, as in Conductor.
fn iso(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn millis_between(from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>) -> i64 {
    match (from, to) {
        (Some(from), Some(to)) => (to - from).num_milliseconds().max(0),
        _ => 0,
    }
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// ` AND (…)` when one of the columns contains the text.
fn text_condition(text: Option<&str>, columns: [&str; 3]) -> String {
    let Some(text) = search_query::free_text(text) else {
        return String::new();
    };
    let pattern = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = quoted(&format!("%{pattern}%"));
    format!(
        " AND ({})",
        columns
            .map(|column| format!("{column} ILIKE {pattern}"))
            .join(" OR ")
    )
}

fn task_filter(query: Option<&str>, text: Option<&str>) -> Result<String, EngineError> {
    let mut filter = search_query::task_conditions(query)?;
    filter.push_str(&text_condition(
        text,
        ["task_def_name", "reference_task_name", "task_id"],
    ));
    Ok(filter)
}

fn decode_cursor(cursor: &str) -> Option<(i64, String)> {
    let decoded = base64_decode(cursor.as_bytes())?;
    let cursor: Value = serde_json::from_slice(&decoded).ok()?;
    let id = cursor.get("id")?.as_str()?.to_string();
    Some((cursor.get("us")?.as_i64()?, id))
}

/// Run a search on every shard and merge the page that was asked for.
async fn on_shards<R>(
    shards: &[DbPool],
    count: String,
    page: impl Fn(i64) -> String,
    order: &Order,
    (start, size): (i64, i64),
) -> Result<(i64, Vec<R>), EngineError>
where
    R: Sorted + Send + Unpin + for<'r> sqlx::FromRow<'r, PgRow>,
{
    let db_error = |e: sqlx::Error| EngineError::Database(e.to_string());
    let (start, size) = (start.max(0), size.max(0));
    let page = page(start.saturating_add(size));
    let found = try_join_all(shards.iter().map(|shard| {
        // Safe as SQL: every text from outside is quoted
        let (count, page) = (count.clone(), page.clone());
        async move {
            tokio::try_join!(
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count)).fetch_one(shard),
                sqlx::query_as::<_, R>(sqlx::AssertSqlSafe(page)).fetch_all(shard),
            )
        }
    }))
    .await
    .map_err(db_error)?;

    let total = found.iter().map(|(count, _)| count).sum();
    let mut rows: Vec<R> = found.into_iter().flat_map(|(_, rows)| rows).collect();
    rows.sort_by(|a, b| {
        let ((a, a_id), (b, b_id)) = (a.key(), b.key());
        let ordering = compare(a, b).then_with(|| a_id.cmp(b_id));
        if order.descending {
            ordering.reverse()
        } else {
            ordering
        }
    });
    let rows = rows.into_iter().skip(start as usize).take(size as usize);
    Ok((total, rows.collect()))
}

impl WorkflowEngine {
    pub async fn search_workflows(
        &self,
        search: WorkflowSearch<'_>,
    ) -> Result<SearchResult<WorkflowSummary>, EngineError> {
        let mut filter = String::from(" WHERE TRUE");
        if search.by_tasks {
            let tasks = task_filter(search.query, search.free_text)?;
            if !tasks.is_empty() {
                filter.push_str(&format!(
                    " AND workflow_id IN (SELECT workflow_instance_id FROM task WHERE TRUE{tasks})"
                ));
            }
        } else {
            filter.push_str(&search_query::workflow_conditions(search.query)?);
            filter.push_str(&text_condition(
                search.free_text,
                ["workflow_name", "correlation_id", "workflow_id"],
            ));
        }
        if search.root_only {
            filter.push_str(" AND parent_workflow_id IS NULL");
        }
        for (column, value) in [("status", search.status), ("workflow_name", search.name)] {
            if let Some(value) = value {
                filter.push_str(&format!(" AND {column} = {}", quoted(value)));
            }
        }
        for tag in search.tags.into_iter().flatten() {
            let tag = quoted(&json!([tag]).to_string());
            filter.push_str(&format!(" AND tags @> {tag}::jsonb"));
        }

        // A cursor continues after the last workflow of the page before. It only
        // works with the default order.
        let order = search_query::workflow_order(search.sort)?;
        let sorted = search_query::sort_field(search.sort).is_some();
        let cursor = search.cursor.filter(|_| !sorted).and_then(decode_cursor);
        let mut start = search.start;
        if let Some((micros, id)) = &cursor {
            start = 0;
            filter.push_str(&format!(
                " AND (start_time, workflow_id) < (TIMESTAMPTZ 'epoch' + {micros} * INTERVAL '1 microsecond', {})",
                quoted(id)
            ));
        }

        let Order { column, descending } = &order;
        let direction = if *descending { "DESC" } else { "ASC" };
        let failed = |name: &str| {
            format!(
                "CASE WHEN status IN ('RUNNING', 'PAUSED', 'COMPLETED') THEN ARRAY[]::text[] ELSE \
                 ARRAY(SELECT t.{name} FROM task t WHERE t.workflow_instance_id = workflow.workflow_id \
                 AND t.status IN ('FAILED', 'FAILED_WITH_TERMINAL_ERROR', 'TIMED_OUT') ORDER BY t.seq) END"
            )
        };
        let classifier = search_query::CLASSIFIER;
        let (failed_references, failed_names) =
            (failed("reference_task_name"), failed("task_def_name"));
        let (total, rows) = on_shards::<WorkflowSummaryRow>(
            self.shards.read_shards(),
            format!("SELECT COUNT(*) FROM workflow{filter}"),
            |limit| {
                format!(
                    "SELECT workflow_id, workflow_name, workflow_version, status, start_time, end_time, update_time, \
                     input::text, output::text, correlation_id, priority, parent_workflow_id, created_by, \
                     reason_for_incompletion, task_to_domain, {failed_references} AS failed_references, \
                     {failed_names} AS failed_names, {classifier} AS classifier, to_jsonb({column}) AS sort_key \
                     FROM workflow{filter} ORDER BY {column} {direction}, workflow_id {direction} LIMIT {limit}"
                )
            },
            &order,
            (start, search.size),
        )
        .await?;

        let next_cursor = rows.last().filter(|_| !sorted).map(|last| {
            let cursor =
                json!({ "us": last.start_time.timestamp_micros(), "id": last.workflow_id });
            base64_encode(cursor.to_string().as_bytes())
        });
        Ok(SearchResult {
            total_hits: total,
            results: rows.into_iter().map(WorkflowSummary::from).collect(),
            next_cursor,
        })
    }

    pub async fn search_tasks(
        &self,
        search: TaskSearch<'_>,
    ) -> Result<SearchResult<TaskSummary>, EngineError> {
        let mut filter = String::from(" WHERE TRUE");
        filter.push_str(&task_filter(search.query, search.free_text)?);
        for (column, value) in [
            ("workflow_instance_id", search.workflow_id),
            (search_query::VISIBLE_TYPE, search.task_type),
            ("status", search.status),
        ] {
            if let Some(value) = value {
                filter.push_str(&format!(" AND {column} = {}", quoted(value)));
            }
        }
        // The tasks of one workflow are all on its shard.
        let shards = match search.workflow_id {
            Some(id) => std::slice::from_ref(self.shards.read_shard_for(id)),
            None => self.shards.read_shards(),
        };
        let order = search_query::task_order(search.sort)?;
        let Order { column, descending } = &order;
        let direction = if *descending { "DESC" } else { "ASC" };
        let (total, rows) = on_shards::<TaskSummaryRow>(
            shards,
            format!("SELECT COUNT(*) FROM task{filter}"),
            |limit| {
                format!(
                    "SELECT t.*, w.workflow_name, w.correlation_id, w.priority AS workflow_priority FROM ( \
                       SELECT task_id, workflow_instance_id, task_type, task_def_name, status, scheduled_time, \
                         start_time, end_time, update_time, input_data::text AS input, output_data::text AS output, \
                         reason_for_incompletion, domain, to_jsonb({column}) AS sort_key \
                       FROM task{filter} ORDER BY {column} {direction}, task_id {direction} LIMIT {limit} \
                     ) t JOIN workflow w ON w.workflow_id = t.workflow_instance_id"
                )
            },
            &order,
            (search.start, search.size),
        )
        .await?;
        Ok(SearchResult {
            total_hits: total,
            results: rows.into_iter().map(TaskSummary::from).collect(),
            next_cursor: None,
        })
    }
}

impl From<WorkflowSummaryRow> for WorkflowSummary {
    fn from(r: WorkflowSummaryRow) -> Self {
        let unique = |names: Vec<String>| {
            let mut unique: Vec<String> = Vec::new();
            for name in names {
                if !unique.contains(&name) {
                    unique.push(name);
                }
            }
            unique
        };
        WorkflowSummary {
            workflow_id: r.workflow_id,
            workflow_type: r.workflow_name,
            version: r.workflow_version,
            status: serde_json::from_value(Value::String(r.status))
                .unwrap_or(WorkflowStatus::Running),
            classifier: Some(r.classifier),
            start_time: Some(iso(r.start_time)),
            update_time: Some(iso(r.update_time)),
            end_time: r.end_time.map(iso),
            execution_time: Some(millis_between(Some(r.start_time), r.end_time)),
            input_size: r.input.as_ref().map(|text| text.len() as i64),
            output_size: r.output.as_ref().map(|text| text.len() as i64),
            input: r.input,
            output: r.output,
            correlation_id: r.correlation_id,
            reason_for_incompletion: r.reason_for_incompletion,
            event: None,
            failed_reference_task_names: Some(unique(r.failed_references).join(",")),
            failed_task_names: unique(r.failed_names),
            external_input_payload_storage_path: None,
            external_output_payload_storage_path: None,
            priority: r.priority,
            created_by: r.created_by,
            task_to_domain: Some(r.task_to_domain.0),
            idempotency_key: None,
            parent_workflow_id: Some(r.parent_workflow_id.unwrap_or_default()),
        }
    }
}

impl From<TaskSummaryRow> for TaskSummary {
    fn from(r: TaskSummaryRow) -> Self {
        TaskSummary {
            workflow_id: Some(r.workflow_instance_id),
            workflow_type: Some(r.workflow_name),
            workflow_priority: Some(r.workflow_priority),
            correlation_id: r.correlation_id,
            task_id: Some(r.task_id),
            task_type: Some(r.task_type),
            task_def_name: Some(r.task_def_name),
            status: serde_json::from_value(Value::String(r.status)).ok(),
            scheduled_time: Some(iso(r.scheduled_time)),
            start_time: r.start_time.map(iso),
            update_time: Some(iso(r.update_time)),
            end_time: r.end_time.map(iso),
            queue_wait_time: Some(millis_between(Some(r.scheduled_time), r.start_time)),
            execution_time: Some(millis_between(r.start_time, r.end_time)),
            reason_for_incompletion: r.reason_for_incompletion,
            input: r.input,
            output: r.output,
            domain: r.domain,
            external_input_payload_storage_path: None,
            external_output_payload_storage_path: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_compare_as_in_postgres() {
        assert_eq!(compare(&json!(2), &json!(10)), Ordering::Less);
        assert_eq!(compare(&json!("b"), &json!("a")), Ordering::Greater);
        assert_eq!(compare(&Value::Null, &json!("z")), Ordering::Greater);
        // Whole seconds have no fraction in Postgres.
        let (whole, later) = ("2026-01-01T00:00:01+00:00", "2026-01-01T00:00:01.5+00:00");
        assert_eq!(compare(&json!(whole), &json!(later)), Ordering::Less);
    }

    #[test]
    fn text_from_outside_stays_text() {
        assert_eq!(text_condition(Some("*"), ["a", "b", "c"]), "");
        assert_eq!(
            text_condition(Some("o'x_%"), ["a", "b", "c"]),
            " AND (a ILIKE '%o''x\\_\\%%' OR b ILIKE '%o''x\\_\\%%' OR c ILIKE '%o''x\\_\\%%')"
        );
    }

    #[test]
    fn cursors_that_make_no_sense_are_ignored() {
        let cursor = base64_encode(br#"{"us":5,"id":"w"}"#);
        assert_eq!(decode_cursor(&cursor), Some((5, "w".into())));
        assert_eq!(decode_cursor("%%"), None);
        assert_eq!(decode_cursor(&base64_encode(b"{}")), None);
    }
}
