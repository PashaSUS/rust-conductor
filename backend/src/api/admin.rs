use actix_web::{HttpResponse, web};

use crate::engine::{EngineError, WorkflowEngine, is_task_terminal, parse_task_status};
use crate::models::TaskUpdateRequest;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/admin")
            .route("/config", web::get().to(get_all_config))
            .route("/sweep/{workflowId}", web::post().to(sweep_workflow))
            .route("/queues", web::get().to(queues))
            .route(
                "/sweep/requeue/{workflowId}",
                web::post().to(requeue_workflow),
            )
            .route(
                "/consistency/verifyAndRepair/{workflowId}",
                web::post().to(repair_workflow),
            )
            .route("/requeue", web::post().to(requeue_all_scheduled))
            .route("/task/{taskType}", web::get().to(get_tasks_for_type))
            .route(
                "/task/{taskType}/requeuetasks",
                web::post().to(requeue_pending_tasks),
            ),
    );
    cfg.service(
        web::scope("/queue")
            .route("/pause/{queueName}", web::put().to(pause_queue))
            .route("/resume/{queueName}", web::put().to(resume_queue))
            .route("/status/{queueName}", web::get().to(queue_status))
            .route("", web::get().to(event_queues))
            .route("/", web::get().to(event_queues))
            .route("/size", web::get().to(event_queues))
            .route(
                "/update/{workflowId}/task/{taskId}/{status}",
                web::post().to(update_waiting_task),
            )
            .route(
                "/update/{workflowId}/{taskRefName}/{status}",
                web::post().to(update_waiting_task_by_name),
            ),
    );
    cfg.route("/metrics", web::get().to(pool_metrics));
}

async fn get_all_config(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let config = engine.get_all_config().await?;
    Ok(HttpResponse::Ok().json(config))
}

async fn sweep_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.sweep_workflow(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

#[derive(serde::Deserialize)]
struct QueuesQuery {
    #[serde(default)]
    verbose: bool,
}

async fn queues(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<QueuesQuery>,
) -> Result<HttpResponse, EngineError> {
    Ok(if query.verbose {
        HttpResponse::Ok().json(engine.get_all_queue_details_verbose().await?)
    } else {
        HttpResponse::Ok().json(engine.get_all_queue_details().await?)
    })
}

/// Have a workflow looked at now. The answer says whether it had to be put back
/// into Conductor's queue of workflows. There is no such queue here, so for a
/// workflow that exists it is always "false".
async fn requeue_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    let requeued = match engine.sweep_workflow(&path).await {
        Ok(()) => false,
        Err(EngineError::NotFound(_)) => true,
        Err(e) => return Err(e),
    };
    Ok(super::plain_text(format!("{requeued}.{path}")))
}

/// Queue the waiting tasks of a workflow again and look for its next step.
async fn repair_workflow(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    let repaired = engine.repair_workflow(&path).await?;
    Ok(super::plain_text(format!("{repaired}.{path}")))
}

/// Conductor lists the queues that external events finish WAIT tasks through.
/// Here only the HTTP calls below do that, so there are none.
async fn event_queues() -> HttpResponse {
    HttpResponse::Ok().json(serde_json::json!({}))
}

async fn update_waiting_task_by_name(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String, String)>,
    body: web::Json<serde_json::Value>,
) -> Result<HttpResponse, EngineError> {
    let (workflow_id, name, status) = path.into_inner();
    let updated = engine
        .update_task_by_ref_name(&workflow_id, &name, &status, &body, None)
        .await?;
    match updated {
        Some(_) => Ok(HttpResponse::Ok().finish()),
        None => Err(EngineError::NotFound(format!(
            "Found no running task {name} of workflow {workflow_id} to update"
        ))),
    }
}

async fn update_waiting_task(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, String, String)>,
    body: web::Json<serde_json::Value>,
) -> Result<HttpResponse, EngineError> {
    let (workflow_id, task_id, status) = path.into_inner();
    let task = engine.get_task(&task_id).await?;
    if task.workflow_instance_id != workflow_id || is_task_terminal(&task.status) {
        return Err(EngineError::NotFound(format!(
            "Found no running task {task_id} of workflow {workflow_id} to update"
        )));
    }
    engine
        .update_task(&TaskUpdateRequest {
            task_id,
            workflow_instance_id: workflow_id,
            status: parse_task_status(&status)?,
            output_data: body.into_inner(),
            ..Default::default()
        })
        .await?;
    Ok(HttpResponse::Ok().finish())
}

async fn pause_queue(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.pause_queue(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn resume_queue(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.resume_queue(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn queue_status(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let paused = engine.is_queue_paused(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "paused": paused })))
}

async fn get_tasks_for_type(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let tasks = engine.get_tasks_for_type(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(tasks))
}

async fn requeue_pending_tasks(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let count = engine.requeue_pending_tasks(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(count))
}

/// Re-enqueue ALL SCHEDULED worker tasks across every task type.
/// Use this to immediately recover from a split-brain state where
/// `GET /api/tasks/queue/all` shows queued tasks but poll returns empty.
async fn requeue_all_scheduled(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let recovered = engine.sweep_orphaned_tasks().await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "requeued": recovered })))
}

async fn pool_metrics(engine: web::Data<WorkflowEngine>) -> HttpResponse {
    crate::metrics::collect_pool_metrics(&engine);
    let body = crate::metrics::encode_metrics();
    HttpResponse::Ok()
        .content_type("text/plain; version=0.0.4; charset=utf-8")
        .body(body)
}
