use actix_web::{HttpResponse, web};
use serde_json::Value;

use crate::engine::WorkflowEngine;
use crate::engine::search::TaskSearch;
use crate::engine::signals::ReturnStrategy;
use crate::models::{SearchResult, TaskDef, TaskSummary, TaskUpdateRequest};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/tasks")
            .route("", web::post().to(update_task))
            .route("/update-v2", web::post().to(update_task_and_poll))
            .route("/search", web::get().to(search_tasks))
            .route("/search-v2", web::get().to(search_full_tasks))
            .route("/poll/{taskType}", web::get().to(poll_task))
            .route("/poll/batch/{taskType}", web::get().to(batch_poll))
            .route("/queue/size", web::get().to(queue_size))
            .route("/queue/sizes", web::get().to(queue_sizes))
            .route("/queue/requeue/{taskType}", web::post().to(requeue_tasks))
            .route("/queue/all", web::get().to(queue_all))
            .route("/queue/all/verbose", web::get().to(queue_all_verbose))
            .route("/queue/polldata", web::get().to(poll_data))
            .route("/queue/polldata/all", web::get().to(poll_data_all))
            .route("/in_progress/{taskType}", web::get().to(in_progress_tasks))
            .route(
                "/in_progress/{workflowId}/{taskRefName}",
                web::get().to(in_progress_task_for_workflow),
            )
            .route("/register/{taskType}", web::post().to(register_task_type))
            .route(
                "/external-storage-location",
                web::get().to(super::external::storage_location),
            )
            .route(
                "/externalstoragelocation",
                web::get().to(super::external::storage_location),
            )
            // Before the route for any reference name and status
            .route("/{workflowId}/{status}/signal", web::post().to(signal))
            .route(
                "/{workflowId}/{status}/signal/sync",
                web::post().to(signal_and_wait),
            )
            .route(
                "/{workflowId}/{taskRefName}/{status}",
                web::post().to(update_task_by_ref_name),
            )
            .route(
                "/{workflowId}/{taskRefName}/{status}/sync",
                web::post().to(update_task_and_get_workflow),
            )
            .route("/{taskId}", web::get().to(get_task))
            .route("/{taskId}/ack", web::post().to(ack_task))
            .route("/{taskId}/log", web::get().to(get_task_logs))
            .route("/{taskId}/log", web::post().to(add_task_log))
            .route("/{taskId}/heartbeat", web::post().to(heartbeat_task)),
    );
}

async fn poll_task(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<PollQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let task_type = path.into_inner();
    let task = engine
        .poll_task(
            &task_type,
            query.worker_id.as_deref(),
            query.domain.as_deref(),
        )
        .await?;
    match task {
        Some(t) => Ok(HttpResponse::Ok().json(t)),
        None => Ok(HttpResponse::NoContent().finish()),
    }
}

async fn batch_poll(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<BatchPollQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let task_type = path.into_inner();
    let tasks = engine
        .batch_poll_tasks(
            &task_type,
            query.worker_id.as_deref(),
            query.count.unwrap_or(1) as usize,
            query.timeout.unwrap_or(100),
            query.domain.as_deref(),
        )
        .await?;
    Ok(HttpResponse::Ok().json(tasks))
}

async fn update_task(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<TaskUpdateRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    crate::engine::check_task_update(&body)?;
    let id = engine.update_task(&body).await?;
    Ok(super::plain_text(id))
}

/// Reports a result and returns the worker's next task, if one is waiting.
async fn update_task_and_poll(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<TaskUpdateRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    crate::engine::check_task_update(&body)?;
    match engine.update_task_and_poll(&body).await? {
        Some(task) => Ok(HttpResponse::Ok().json(task)),
        None => Ok(HttpResponse::NoContent().finish()),
    }
}

async fn get_task(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let task = engine.get_task(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(task))
}

async fn ack_task(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<PollQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let acked = engine
        .ack_task(&path.into_inner(), query.worker_id.as_deref())
        .await?;
    Ok(HttpResponse::Ok().json(acked))
}

async fn get_task_logs(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let logs = engine.get_task_logs(&path.into_inner()).await?;
    if logs.is_empty() {
        return Ok(HttpResponse::NoContent().finish());
    }
    Ok(HttpResponse::Ok().json(logs))
}

async fn add_task_log(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: web::Bytes,
) -> Result<HttpResponse, crate::engine::EngineError> {
    // The body is the log line itself; `{"log": "..."}` is accepted as well.
    let log = match serde_json::from_slice::<LogMessage>(&body) {
        Ok(message) => message.log,
        Err(_) => String::from_utf8_lossy(&body).into_owned(),
    };
    engine.add_task_log(&path.into_inner(), &log).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn search_tasks(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<TaskSearchQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    Ok(HttpResponse::Ok().json(run_search(&engine, &query).await?))
}

/// Like `/search`, with whole tasks instead of summaries.
async fn search_full_tasks(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<TaskSearchQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let found = run_search(&engine, &query).await?;
    let ids = found
        .results
        .into_iter()
        .filter_map(|t| t.task_id)
        .collect();
    Ok(HttpResponse::Ok().json(SearchResult {
        total_hits: found.total_hits,
        results: engine.get_tasks(ids).await?,
        next_cursor: None,
    }))
}

async fn run_search(
    engine: &WorkflowEngine,
    query: &TaskSearchQuery,
) -> Result<SearchResult<TaskSummary>, crate::engine::EngineError> {
    engine
        .search_tasks(TaskSearch {
            workflow_id: query.workflow_id.as_deref(),
            task_type: query.task_type.as_deref(),
            status: query.status.as_deref(),
            free_text: query.free_text.as_deref(),
            query: query.query.as_deref(),
            start: query.start.unwrap_or(0),
            size: query.size.unwrap_or(100),
            sort: query.sort.as_deref(),
        })
        .await
}

/// All queues, or only those named by `taskType`, which may be repeated.
async fn queue_sizes(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<Vec<(String, String)>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let mut sizes = engine.get_queue_sizes().await?;
    let wanted: Vec<&str> = query
        .iter()
        .filter(|(key, _)| key == "taskType")
        .flat_map(|(_, value)| value.split(','))
        .collect();
    if !wanted.is_empty() {
        sizes = wanted
            .iter()
            .map(|name| (name.to_string(), sizes.get(*name).copied().unwrap_or(0)))
            .collect();
    }
    Ok(HttpResponse::Ok().json(sizes))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueSizeQuery {
    task_type: String,
    domain: Option<String>,
}

async fn queue_size(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<QueueSizeQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let queue = match query.domain.as_deref().filter(|d| !d.is_empty()) {
        Some(domain) => format!("{domain}:{}", query.task_type),
        None => query.task_type.clone(),
    };
    let sizes = engine.get_queue_sizes().await?;
    Ok(HttpResponse::Ok().json(sizes.get(&queue).copied().unwrap_or(0)))
}

async fn requeue_tasks(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let count = engine.requeue_pending_tasks(&path.into_inner()).await?;
    Ok(super::plain_text(count))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollQuery {
    #[serde(alias = "workerid")]
    worker_id: Option<String>,
    #[serde(default)]
    domain: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchPollQuery {
    #[serde(alias = "workerid")]
    worker_id: Option<String>,
    count: Option<i32>,
    timeout: Option<u64>,
    #[serde(default)]
    domain: Option<String>,
}

#[derive(serde::Deserialize)]
struct LogMessage {
    log: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskSearchQuery {
    workflow_id: Option<String>,
    task_type: Option<String>,
    status: Option<String>,
    free_text: Option<String>,
    query: Option<String>,
    start: Option<i64>,
    size: Option<i64>,
    sort: Option<String>,
}

async fn update_task_by_ref_name(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String, String)>,
    query: web::Query<WorkerQuery>,
    body: web::Json<Value>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, task_ref_name, status) = path.into_inner();
    let task_id = engine
        .update_task_by_ref_name(
            &workflow_id,
            &task_ref_name,
            &status,
            &body,
            query.worker_id.as_deref(),
        )
        .await?;
    Ok(match task_id {
        Some(task_id) => super::plain_text(task_id),
        None => HttpResponse::Ok().finish(),
    })
}

/// Like the update by reference name, but returns the workflow.
async fn update_task_and_get_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String, String)>,
    query: web::Query<WorkerQuery>,
    body: web::Json<Value>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, task_ref_name, status) = path.into_inner();
    let updated = engine
        .update_task_by_ref_name(
            &workflow_id,
            &task_ref_name,
            &status,
            &body,
            query.worker_id.as_deref(),
        )
        .await?;
    if updated.is_none() {
        return Err(crate::engine::EngineError::NotFound(format!(
            "Found no running task {task_ref_name} of workflow {workflow_id} to update"
        )));
    }
    Ok(HttpResponse::Ok().json(engine.get_workflow(&workflow_id).await?))
}

/// Finish the task a workflow is blocked on, if there is one.
async fn signal(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String)>,
    body: Option<web::Json<Value>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, status) = path.into_inner();
    engine
        .signal_workflow(&workflow_id, &status, &output_of(body))
        .await?;
    Ok(HttpResponse::Ok().finish())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalQuery {
    #[serde(default)]
    return_strategy: ReturnStrategy,
    timeout_millis: Option<u64>,
}

/// Like `signal`, then wait for the workflow to end or to block again.
async fn signal_and_wait(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String)>,
    query: web::Query<SignalQuery>,
    body: Option<web::Json<Value>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, status) = path.into_inner();
    let timeout = std::time::Duration::from_millis(query.timeout_millis.unwrap_or(5000));
    let answer = engine
        .signal_workflow_and_wait(
            &workflow_id,
            &status,
            &output_of(body),
            query.return_strategy,
            timeout,
        )
        .await?;
    Ok(HttpResponse::Ok().json(answer))
}

fn output_of(body: Option<web::Json<Value>>) -> Value {
    body.map(web::Json::into_inner)
        .filter(|output| !output.is_null())
        .unwrap_or_else(|| Value::Object(Default::default()))
}

#[derive(serde::Deserialize)]
struct WorkerQuery {
    #[serde(rename = "workerid", alias = "workerId")]
    worker_id: Option<String>,
}

async fn in_progress_tasks(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let tasks = engine.get_in_progress_tasks(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(tasks))
}

async fn in_progress_task_for_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, task_ref_name) = path.into_inner();
    let task = engine
        .get_in_progress_task_for_workflow(&workflow_id, &task_ref_name)
        .await?;
    match task {
        Some(t) => Ok(HttpResponse::Ok().json(t)),
        None => Ok(HttpResponse::NoContent().finish()),
    }
}

async fn queue_all(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let details = engine.get_all_queue_details().await?;
    Ok(HttpResponse::Ok().json(details))
}

async fn queue_all_verbose(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let details = engine.get_all_queue_details_verbose().await?;
    Ok(HttpResponse::Ok().json(details))
}

async fn poll_data(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<PollDataQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let task_type = query.task_type.as_deref().unwrap_or("");
    let data = engine.get_poll_data(task_type).await?;
    Ok(HttpResponse::Ok().json(data))
}

async fn poll_data_all(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let data = engine.get_all_poll_data().await?;
    Ok(HttpResponse::Ok().json(data))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollDataQuery {
    task_type: Option<String>,
}

// ── 110. Task Heartbeat ────────────────────────────────────────────────

async fn heartbeat_task(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.heartbeat_task(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "acknowledged": true })))
}

/// Dynamic task registration — workers can register a task type at runtime.
async fn register_task_type(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: Option<web::Json<TaskDef>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let task_type = path.into_inner();
    let def = match body {
        Some(b) => {
            let mut d = b.into_inner();
            d.name = task_type;
            d
        }
        None => TaskDef {
            name: task_type,
            description: None,
            retry_count: 3,
            retry_logic: Default::default(),
            retry_delay_seconds: 60,
            timeout_seconds: 3600,
            timeout_policy: Default::default(),
            response_timeout_seconds: 600,
            concurrent_exec_limit: None,
            input_keys: vec![],
            output_keys: vec![],
            input_parameter_definitions: vec![],
            output_parameter_definitions: vec![],
            input_template: Default::default(),
            rate_limit_per_frequency: None,
            rate_limit_frequency_in_seconds: None,
            owner_email: None,
            poll_timeout_seconds: None,
            backoff_scale_factor: 1,
            total_timeout_seconds: None,
            owner_app: None,
            create_time: None,
            update_time: None,
            created_by: None,
            updated_by: None,
            base_type: None,
            isolation_group_id: None,
            execution_name_space: None,
            input_schema: None,
            output_schema: None,
            enforce_schema: false,
            retry_on_errors: vec![],
            env_vars: None,
            runtime_metadata: vec![],
        },
    };
    let result = engine.register_task_def(&def).await?;
    Ok(HttpResponse::Ok().json(result))
}
