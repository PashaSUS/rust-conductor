//! Conductor's API for schedules.

use actix_web::{HttpResponse, http::StatusCode, web};
use serde::Deserialize;

use crate::engine::schedule_api::{ScheduleSearch, WorkflowSchedule};
use crate::engine::{EngineError, WorkflowEngine};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/scheduler")
            .route("/schedules", web::get().to(list))
            .route("/schedules", web::post().to(save))
            .route("/schedules/search", web::get().to(search))
            .route("/schedules/{name}", web::get().to(get))
            .route("/schedules/{name}", web::delete().to(delete))
            .route("/schedules/{name}/pause", web::put().to(pause))
            .route("/schedules/{name}/resume", web::put().to(resume))
            .route("/bulk/pause", web::put().to(bulk_pause))
            .route("/bulk/resume", web::put().to(bulk_resume))
            .route("/search/executions", web::get().to(search_executions))
            .route("/nextFewSchedules", web::get().to(next_few))
            .route("/admin/pause", web::get().to(pause_all))
            .route("/admin/resume", web::get().to(resume_all))
            .route("/admin/requeue", web::get().to(requeue)),
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    workflow_name: Option<String>,
}

async fn list(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<ListQuery>,
) -> Result<HttpResponse, EngineError> {
    let search = ScheduleSearch {
        workflow_name: query.into_inner().workflow_name,
        size: Some(usize::MAX),
        ..Default::default()
    };
    let found = engine.search_workflow_schedules(&search).await?;
    Ok(HttpResponse::Ok().json(found.results))
}

async fn save(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<WorkflowSchedule>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.save_workflow_schedule(body.into_inner()).await?))
}

async fn search(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<ScheduleSearch>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.search_workflow_schedules(&query).await?))
}

async fn get(
    engine: web::Data<WorkflowEngine>,
    name: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.get_workflow_schedule(&name).await?))
}

/// Deleting a schedule that does not exist is fine too.
async fn delete(
    engine: web::Data<WorkflowEngine>,
    name: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    match engine.delete_schedule(&name).await {
        Ok(()) | Err(EngineError::NotFound(_)) => Ok(HttpResponse::Ok().finish()),
        Err(e) => Err(e),
    }
}

#[derive(Deserialize)]
struct PauseQuery {
    reason: Option<String>,
}

async fn pause(
    engine: web::Data<WorkflowEngine>,
    name: web::Path<String>,
    query: web::Query<PauseQuery>,
) -> Result<HttpResponse, EngineError> {
    engine
        .pause_workflow_schedule(&name, query.reason.as_deref())
        .await?;
    Ok(HttpResponse::Ok().finish())
}

async fn resume(
    engine: web::Data<WorkflowEngine>,
    name: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    engine.resume_workflow_schedule(&name).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn bulk_pause(
    engine: web::Data<WorkflowEngine>,
    names: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.bulk_set_schedules(&names, true).await?))
}

async fn bulk_resume(
    engine: web::Data<WorkflowEngine>,
    names: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.bulk_set_schedules(&names, false).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionQuery {
    query: Option<String>,
    free_text: Option<String>,
    sort: Option<String>,
    start: Option<i64>,
    size: Option<i64>,
}

async fn search_executions(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<ExecutionQuery>,
) -> Result<HttpResponse, EngineError> {
    let found = engine
        .search_schedule_executions(
            query.query.as_deref(),
            query.free_text.as_deref(),
            query.sort.as_deref(),
            query.start.unwrap_or(0),
            query.size.unwrap_or(100),
        )
        .await?;
    Ok(HttpResponse::Ok().json(found))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NextQuery {
    cron_expression: String,
    schedule_start_time: Option<i64>,
    schedule_end_time: Option<i64>,
    limit: Option<usize>,
}

async fn next_few(query: web::Query<NextQuery>) -> HttpResponse {
    match WorkflowEngine::next_few_schedules(
        &query.cron_expression,
        query.schedule_start_time,
        query.schedule_end_time,
        query.limit.unwrap_or(5),
    ) {
        Ok(times) => HttpResponse::Ok().json(times),
        // The status Conductor uses
        Err(_) => super::error(StatusCode::INTERNAL_SERVER_ERROR, "Invalid cron expression"),
    }
}

async fn pause_all(engine: web::Data<WorkflowEngine>) -> Result<HttpResponse, EngineError> {
    engine.set_scheduler_paused(true).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "status": "done" })))
}

async fn resume_all(engine: web::Data<WorkflowEngine>) -> Result<HttpResponse, EngineError> {
    engine.set_scheduler_paused(false).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "status": "done" })))
}

/// Conductor queues the records of runs that still have to be archived. Here
/// they are written at once, so there is never one to queue.
async fn requeue(engine: web::Data<WorkflowEngine>) -> HttpResponse {
    engine.wake_scheduler();
    HttpResponse::Ok().json(serde_json::json!({ "recordIds.size": 0, "sampleIds": [] }))
}
