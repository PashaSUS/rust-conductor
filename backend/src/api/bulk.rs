use actix_web::{HttpResponse, web};

use crate::engine::WorkflowEngine;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/workflow/bulk")
            .route("/pause", web::put().to(bulk_pause))
            .route("/resume", web::put().to(bulk_resume))
            .route("/retry", web::post().to(bulk_retry))
            .route("/restart", web::post().to(bulk_restart))
            .route("/terminate", web::post().to(bulk_terminate))
            .route("/remove", web::delete().to(bulk_remove))
            .route(
                "/terminate-remove",
                web::delete().to(bulk_terminate_and_remove),
            )
            .route("/search", web::post().to(bulk_search)),
    );
}

async fn bulk_pause(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let result = engine.bulk_pause(&body).await?;
    Ok(HttpResponse::Ok().json(result))
}

async fn bulk_resume(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let result = engine.bulk_resume(&body).await?;
    Ok(HttpResponse::Ok().json(result))
}

async fn bulk_retry(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let result = engine.bulk_retry(&body).await?;
    Ok(HttpResponse::Ok().json(result))
}

async fn bulk_restart(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<super::workflow::RestartQuery>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let result = engine
        .bulk_restart(&body, query.use_latest_definitions.unwrap_or(false))
        .await?;
    Ok(HttpResponse::Ok().json(result))
}

async fn bulk_terminate(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<BulkRemoveQuery>,
    body: web::Json<BulkTerminateRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (ids, reason) = match body.into_inner() {
        BulkTerminateRequest::Ids(ids) => (ids, None),
        BulkTerminateRequest::WithReason {
            workflow_ids,
            reason,
        } => (workflow_ids, reason),
    };
    let reason = reason.as_deref().or(query.reason.as_deref());
    Ok(HttpResponse::Ok().json(engine.bulk_terminate(&ids, reason).await?))
}

/// Conductor takes a plain list of ids and `?reason=`; the object form is ours.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum BulkTerminateRequest {
    Ids(Vec<String>),
    #[serde(rename_all = "camelCase")]
    WithReason {
        workflow_ids: Vec<String>,
        reason: Option<String>,
    },
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkRemoveQuery {
    reason: Option<String>,
    archive_workflow: Option<bool>,
}

async fn bulk_remove(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<BulkRemoveQuery>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let archive = query.archive_workflow.unwrap_or(true);
    let result = engine.bulk_remove(&body, archive, false, None).await?;
    Ok(HttpResponse::Ok().json(result))
}

async fn bulk_terminate_and_remove(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<BulkRemoveQuery>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let archive = query.archive_workflow.unwrap_or(true);
    let result = engine
        .bulk_remove(&body, archive, true, query.reason.as_deref())
        .await?;
    Ok(HttpResponse::Ok().json(result))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkSearchQuery {
    include_tasks: Option<bool>,
}

async fn bulk_search(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<BulkSearchQuery>,
    body: web::Json<super::OneOrMany<String>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let ids = body.into_inner();
    let found = engine
        .get_workflows(ids.to_vec(), query.include_tasks.unwrap_or(true))
        .await?;
    let missing: std::collections::HashMap<&String, String> = ids
        .iter()
        .filter(|id| !found.iter().any(|w| &w.workflow_id == *id))
        .map(|id| (id, format!("No such workflow found by id: {id}")))
        .collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "bulkErrorResults": missing,
        "bulkSuccessfulResults": found,
    })))
}
