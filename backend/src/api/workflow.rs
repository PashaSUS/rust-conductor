use actix_web::{HttpResponse, web};
use serde_json::Value;
use std::collections::HashMap;

use crate::engine::WorkflowEngine;
use crate::engine::search::WorkflowSearch;
use crate::engine::signals::ReturnStrategy;
use crate::engine::workflow_test::WorkflowTestRequest;
use crate::models::{
    ModifyWorkflowRequest, RerunWorkflowRequest, SearchResult, SendSignalRequest, SkipTaskRequest,
    StartWorkflowRequest, Workflow, WorkflowSummary,
};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/workflow")
            .route("", web::post().to(start_workflow))
            .route("/stats", web::get().to(workflow_stats))
            .route("/search", web::get().to(search_workflows))
            .route("/search-v2", web::get().to(search_full_workflows))
            .route("/search-by-tasks", web::get().to(search_by_tasks))
            .route("/search-by-tasks-v2", web::get().to(search_full_by_tasks))
            .route("/test", web::post().to(test_workflow))
            .route(
                "/execute/{name}/{version}",
                web::post().to(execute_workflow),
            )
            .route(
                "/external-storage-location",
                web::get().to(super::external::storage_location),
            )
            .route(
                "/externalstoragelocation",
                web::get().to(super::external::storage_location),
            )
            .route("/signal", web::post().to(send_signal))
            .route("/metrics/{name}", web::get().to(workflow_metrics))
            .route("/running/{name}", web::get().to(get_running_workflows))
            .route("/decide/{workflowId}", web::put().to(decide_workflow))
            .route(
                "/{name}/correlated/{correlationId}",
                web::get().to(get_correlated),
            )
            .route("/{name}/correlated", web::post().to(get_correlated_batch))
            .route("/{workflowId}/tasks", web::get().to(get_workflow_tasks))
            .route(
                "/{workflowId}/terminate-remove",
                web::delete().to(terminate_and_remove),
            )
            .route("/{workflowId}", web::get().to(get_workflow))
            .route("/{workflowId}", web::delete().to(terminate_workflow))
            .route("/{workflowId}/status", web::get().to(get_workflow_status))
            .route("/{workflowId}/remove", web::delete().to(delete_workflow))
            .route("/{workflowId}/pause", web::put().to(pause_workflow))
            .route("/{workflowId}/resume", web::put().to(resume_workflow))
            .route("/{workflowId}/restart", web::post().to(restart_workflow))
            .route("/{workflowId}/retry", web::post().to(retry_workflow))
            .route("/{workflowId}/rerun", web::post().to(rerun_workflow))
            .route(
                "/{workflowId}/resetcallbacks",
                web::post().to(reset_callbacks),
            )
            .route("/{workflowId}/decide", web::put().to(decide_workflow))
            .route("/{workflowId}/modify", web::post().to(modify_workflow))
            .route(
                "/{workflowId}/checkpoint",
                web::post().to(create_checkpoint),
            )
            .route("/{workflowId}/checkpoints", web::get().to(list_checkpoints))
            .route(
                "/{workflowId}/restore/{checkpointId}",
                web::post().to(restore_checkpoint),
            )
            .route(
                "/{workflowId}/variables",
                web::post().to(update_workflow_variables),
            )
            .route(
                "/{workflowId}/skiptask/{taskReferenceName}",
                web::put().to(skip_task),
            )
            .route("/{name}", web::post().to(start_workflow_by_name)),
    );
}

async fn start_workflow(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<StartWorkflowRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    crate::engine::check_start(&body)?;
    let id = engine.start_workflow(&body).await?;
    Ok(super::plain_text(id))
}

async fn get_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<IncludeTasksQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let wf = engine
        .get_workflow_status(&path.into_inner(), query.include_tasks.unwrap_or(true))
        .await?;
    Ok(HttpResponse::Ok().json(wf))
}

async fn terminate_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<ReasonQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine
        .terminate_workflow(&path.into_inner(), query.reason.as_deref())
        .await?;
    Ok(HttpResponse::Ok().finish())
}

async fn pause_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.pause_workflow(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn resume_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.resume_workflow(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn restart_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<RestartQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine
        .restart_workflow(&path, query.use_latest_definitions.unwrap_or(false))
        .await?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RestartQuery {
    pub(super) use_latest_definitions: Option<bool>,
}

async fn retry_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<RetryQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine
        .retry_workflow(&path, query.resume_subworkflow_tasks.unwrap_or(false))
        .await?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetryQuery {
    resume_subworkflow_tasks: Option<bool>,
}

async fn reset_callbacks(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.reset_callbacks(&path).await?;
    Ok(HttpResponse::NoContent().finish())
}

async fn workflow_stats(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let stats = engine.workflow_stats().await?;
    Ok(HttpResponse::Ok().json(stats))
}

async fn search_workflows(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<SearchQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    Ok(HttpResponse::Ok().json(run_search(&engine, &query, false).await?))
}

/// Like `/search`, with whole workflows instead of summaries.
async fn search_full_workflows(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<SearchQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let found = run_search(&engine, &query, false).await?;
    Ok(HttpResponse::Ok().json(in_full(&engine, found).await?))
}

/// Like `/search`, but the query and free text are about tasks.
async fn search_by_tasks(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<SearchQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    Ok(HttpResponse::Ok().json(run_search(&engine, &query, true).await?))
}

async fn search_full_by_tasks(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<SearchQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let found = run_search(&engine, &query, true).await?;
    Ok(HttpResponse::Ok().json(in_full(&engine, found).await?))
}

async fn in_full(
    engine: &WorkflowEngine,
    found: SearchResult<WorkflowSummary>,
) -> Result<SearchResult<Workflow>, crate::engine::EngineError> {
    let ids = found.results.into_iter().map(|w| w.workflow_id).collect();
    Ok(SearchResult {
        total_hits: found.total_hits,
        results: engine.get_workflows(ids, true).await?,
        next_cursor: found.next_cursor,
    })
}

async fn run_search(
    engine: &WorkflowEngine,
    query: &SearchQuery,
    by_tasks: bool,
) -> Result<SearchResult<WorkflowSummary>, crate::engine::EngineError> {
    let tags: Option<Vec<String>> = query.tags.as_ref().map(|t| {
        t.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });
    engine
        .search_workflows(WorkflowSearch {
            status: query.status.as_deref(),
            name: query.workflow_type.as_deref(),
            free_text: query.free_text.as_deref(),
            query: query.query.as_deref(),
            by_tasks,
            tags: tags.as_deref(),
            root_only: query.root_only.unwrap_or(false),
            start: query.start.unwrap_or(0),
            size: query.size.unwrap_or(100),
            sort: query.sort.as_deref(),
            cursor: query.cursor.as_deref(),
        })
        .await
}

/// Run a definition with made-up task results.
async fn test_workflow(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<WorkflowTestRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    Ok(HttpResponse::Ok().json(engine.test_workflow(body.into_inner()).await?))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecuteQuery {
    request_id: Option<String>,
    wait_until_task_ref: Option<String>,
    wait_for_seconds: Option<u64>,
    #[serde(default)]
    return_strategy: ReturnStrategy,
}

/// Start a workflow and wait until it ends or needs something.
async fn execute_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, i32)>,
    query: web::Query<ExecuteQuery>,
    body: web::Json<StartWorkflowRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let mut request = body.into_inner();
    (request.name, request.version) = path.into_inner();
    let query = query.into_inner();
    let answer = engine
        .execute_workflow(
            &request,
            query.request_id,
            query.wait_until_task_ref.as_deref(),
            query.return_strategy,
            std::time::Duration::from_secs(query.wait_for_seconds.unwrap_or(10)),
        )
        .await?;
    Ok(HttpResponse::Ok().json(answer))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CorrelatedQuery {
    include_closed: Option<bool>,
    include_tasks: Option<bool>,
}

async fn get_correlated(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String)>,
    query: web::Query<CorrelatedQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (name, correlation_id) = path.into_inner();
    let workflows = engine
        .get_correlated_workflows(
            &name,
            &[correlation_id],
            query.include_closed.unwrap_or(false),
            query.include_tasks.unwrap_or(false),
        )
        .await?;
    Ok(HttpResponse::Ok().json(workflows))
}

async fn get_correlated_batch(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<CorrelatedQuery>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let workflows = engine
        .get_correlated_workflows(
            &path.into_inner(),
            &body,
            query.include_closed.unwrap_or(false),
            query.include_tasks.unwrap_or(false),
        )
        .await?;
    let mut by_id: HashMap<String, Vec<Workflow>> =
        body.iter().map(|id| (id.clone(), vec![])).collect();
    for workflow in workflows {
        let id = workflow.correlation_id.clone().unwrap_or_default();
        by_id.entry(id).or_default().push(workflow);
    }
    Ok(HttpResponse::Ok().json(by_id))
}

/// `status` may be repeated or hold several values separated by commas.
async fn get_workflow_tasks(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<Vec<(String, String)>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let number = |name: &str, default: usize| {
        let value = query.iter().find(|(key, _)| key == name);
        value.map_or(Ok(default), |(_, v)| v.parse()).map_err(|_| {
            crate::engine::EngineError::InvalidInput(format!("{name} is not a positive number"))
        })
    };
    let (start, count) = (number("start", 0)?, number("count", 15)?);
    let statuses: Vec<String> = query
        .iter()
        .filter(|(key, _)| key == "status")
        .flat_map(|(_, value)| value.split(','))
        .map(|status| status.trim().to_uppercase())
        .filter(|status| !status.is_empty())
        .collect();

    let mut tasks = engine.get_workflow(&path.into_inner()).await?.tasks;
    if !statuses.is_empty() {
        tasks.retain(|task| statuses.contains(&task.status.to_string()));
    }
    Ok(HttpResponse::Ok().json(SearchResult {
        total_hits: tasks.len() as i64,
        results: tasks.into_iter().skip(start).take(count).collect(),
        next_cursor: None,
    }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveQuery {
    reason: Option<String>,
    archive_workflow: Option<bool>,
}

async fn terminate_and_remove(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<RemoveQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine
        .terminate_and_remove(
            &path.into_inner(),
            query.reason.as_deref(),
            query.archive_workflow.unwrap_or(true),
        )
        .await?;
    Ok(HttpResponse::Ok().finish())
}

#[derive(serde::Deserialize)]
struct ReasonQuery {
    reason: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchQuery {
    status: Option<String>,
    workflow_type: Option<String>,
    free_text: Option<String>,
    query: Option<String>,
    start: Option<i64>,
    size: Option<i64>,
    sort: Option<String>,
    tags: Option<String>,
    cursor: Option<String>,
    #[serde(alias = "topLevelOnly")]
    root_only: Option<bool>,
}

async fn rerun_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: Option<web::Json<RerunWorkflowRequest>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let request = body.map(web::Json::into_inner).unwrap_or_default();
    let id = engine.rerun_workflow(&path, &request).await?;
    Ok(super::plain_text(id))
}

async fn decide_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.decide_workflow(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn skip_task(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String)>,
    body: Option<web::Json<SkipTaskRequest>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, task_ref) = path.into_inner();
    let request = body.map(web::Json::into_inner).unwrap_or_default();
    engine.skip_task(&workflow_id, &task_ref, &request).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn get_running_workflows(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<RunningQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let ids = engine
        .get_running_workflows(
            &path.into_inner(),
            query.version,
            query.start_time,
            query.end_time,
        )
        .await?;
    Ok(HttpResponse::Ok().json(ids))
}

async fn delete_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<ArchiveQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine
        .delete_workflow(&path.into_inner(), query.archive_workflow.unwrap_or(true))
        .await?;
    Ok(HttpResponse::Ok().finish())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunningQuery {
    version: Option<i32>,
    start_time: Option<i64>,
    end_time: Option<i64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveQuery {
    archive_workflow: Option<bool>,
}

async fn get_workflow_status(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<StatusQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let wf = engine.get_workflow_status(&path, false).await?;
    let mut status = serde_json::json!({
        "workflowId": wf.workflow_id,
        "status": wf.status,
    });
    if let Some(correlation_id) = wf.correlation_id {
        status["correlationId"] = correlation_id.into();
    }
    if query.include_output.unwrap_or(false) {
        status["output"] = wf.output;
    }
    if query.include_variables.unwrap_or(false) {
        status["variables"] = serde_json::json!(wf.variables);
    }
    Ok(HttpResponse::Ok().json(status))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusQuery {
    include_output: Option<bool>,
    include_variables: Option<bool>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct IncludeTasksQuery {
    include_tasks: Option<bool>,
}

async fn update_workflow_variables(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: web::Json<HashMap<String, Value>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let wf = engine
        .update_workflow_variables(&path.into_inner(), &body)
        .await?;
    Ok(HttpResponse::Ok().json(wf))
}

async fn start_workflow_by_name(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<StartByNameQuery>,
    body: web::Json<Value>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let req = StartWorkflowRequest {
        name: path.into_inner(),
        version: query.version.unwrap_or(0),
        input: body.into_inner(),
        correlation_id: query.correlation_id.clone(),
        priority: query.priority.unwrap_or(0),
        task_to_domain: HashMap::new(),
        workflow_def: None,
        external_input_payload_storage_path: None,
        created_by: None,
        idempotency_key: None,
        idempotency_strategy: None,
        tags: vec![],
        parent_workflow_id: None,
        parent_workflow_task_id: None,
    };
    let id = engine.start_workflow(&req).await.map_err(|e| match e {
        crate::engine::EngineError::NotFound(_) => crate::engine::EngineError::NotFound(format!(
            "No such workflow found by name: {}, version: {}",
            req.name,
            query.version.map_or("null".into(), |v| v.to_string())
        )),
        e => e,
    })?;
    Ok(super::plain_text(id))
}

async fn workflow_metrics(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let metrics = engine.workflow_metrics(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(metrics))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartByNameQuery {
    version: Option<i32>,
    correlation_id: Option<String>,
    priority: Option<i32>,
}

// ── 102. Dynamic Workflow Modification ─────────────────────────────────

async fn modify_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: web::Json<ModifyWorkflowRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let wf = engine
        .modify_running_workflow(&path.into_inner(), &body)
        .await?;
    Ok(HttpResponse::Ok().json(wf))
}

// ── 103. Workflow Signals ──────────────────────────────────────────────

async fn send_signal(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<SendSignalRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let count = engine.send_signal(&body.signal_name, &body.payload).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "signalName": body.signal_name,
        "deliveredTo": count,
    })))
}

// ── 105. Workflow Checkpointing ────────────────────────────────────────

#[derive(serde::Deserialize)]
struct CheckpointRequest {
    label: Option<String>,
}

async fn create_checkpoint(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: Option<web::Json<CheckpointRequest>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let label = body.as_ref().and_then(|b| b.label.as_deref());
    let cp = engine.create_checkpoint(&path.into_inner(), label).await?;
    Ok(HttpResponse::Ok().json(cp))
}

async fn list_checkpoints(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let checkpoints = engine.list_checkpoints(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(checkpoints))
}

async fn restore_checkpoint(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (workflow_id, checkpoint_id) = path.into_inner();
    let new_id = engine
        .restore_checkpoint(&workflow_id, &checkpoint_id)
        .await?;
    Ok(HttpResponse::Ok().json(new_id))
}
