use actix_web::{HttpResponse, web};
use std::collections::BTreeMap;

use crate::engine::{
    WorkflowEngine, check_task_def, check_task_defs, check_workflow_def, check_workflow_defs,
};
use crate::models::{
    BulkResponse, InstantiateTemplateRequest, TaskDef, WorkflowDef, WorkflowDefSummary,
    WorkflowTemplate,
};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/metadata")
            // Workflow definitions
            .route("/workflow", web::post().to(register_workflow_def))
            .route("/workflow", web::put().to(update_workflow_defs))
            .route("/workflow", web::get().to(list_workflow_defs))
            .route("/workflow/names", web::get().to(workflow_names))
            .route(
                "/workflow/names-and-versions",
                web::get().to(workflow_names_and_versions),
            )
            .route(
                "/workflow/latest-versions",
                web::get().to(latest_workflow_defs),
            )
            .route(
                "/workflow/{name}/versions",
                web::get().to(workflow_versions),
            )
            .route("/workflow/{name}", web::get().to(get_workflow_def))
            .route(
                "/workflow/{name}/{version}",
                web::delete().to(delete_workflow_def),
            )
            // Task definitions
            .route("/taskdefs", web::post().to(register_task_defs))
            .route("/taskdefs", web::put().to(update_task_def))
            .route("/taskdefs", web::get().to(list_task_defs))
            .route("/taskdefs/{taskType}", web::get().to(get_task_def))
            .route("/taskdefs/{taskType}", web::delete().to(delete_task_def))
            // Workflow templates
            .route("/template", web::post().to(register_template))
            .route("/template", web::get().to(list_templates))
            .route("/template/{name}", web::get().to(get_template))
            .route("/template/{name}", web::delete().to(delete_template))
            .route(
                "/template/instantiate",
                web::post().to(instantiate_template),
            )
            // 109. Workflow validation
            .route("/workflow/validate", web::post().to(validate_workflow)),
    );
}

async fn register_workflow_def(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<OverwriteQuery>,
    body: web::Json<WorkflowDef>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    check_workflow_def(&body, "registerWorkflowDef")?;
    let def = if query.overwrite.unwrap_or(false) {
        engine.register_workflow_def(&body).await?
    } else {
        engine.create_workflow_def(&body).await?
    };
    Ok(HttpResponse::Ok().json(def))
}

#[derive(serde::Deserialize)]
struct OverwriteQuery {
    overwrite: Option<bool>,
}

async fn workflow_names(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let summaries = engine.workflow_def_summaries(None).await?;
    let mut names: Vec<String> = summaries.into_iter().map(|s| s.name).collect();
    names.dedup();
    Ok(HttpResponse::Ok().json(names))
}

async fn workflow_names_and_versions(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let mut by_name: BTreeMap<String, Vec<WorkflowDefSummary>> = BTreeMap::new();
    for summary in engine.workflow_def_summaries(None).await? {
        by_name
            .entry(summary.name.clone())
            .or_default()
            .push(summary);
    }
    Ok(HttpResponse::Ok().json(by_name))
}

async fn workflow_versions(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let versions = engine.workflow_def_summaries(Some(&path)).await?;
    Ok(HttpResponse::Ok().json(versions))
}

async fn latest_workflow_defs(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    // Sorted by name and version, so the last one of a name wins.
    let latest: BTreeMap<String, WorkflowDef> = engine
        .list_workflow_defs()
        .await?
        .into_iter()
        .map(|def| (def.name.clone(), def))
        .collect();
    Ok(HttpResponse::Ok().json(latest.into_values().collect::<Vec<_>>()))
}

async fn update_workflow_defs(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<super::OneOrMany<WorkflowDef>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    check_workflow_defs(&body, "updateWorkflowDef")?;
    let mut response = BulkResponse::default();
    for def in body.iter() {
        match engine.register_workflow_def(def).await {
            Ok(_) => {
                response.bulk_successful_results.push(def.name.clone());
            }
            Err(e) => {
                response
                    .bulk_error_results
                    .insert(def.name.clone(), e.to_string());
            }
        }
    }
    Ok(HttpResponse::Ok().json(response))
}

async fn list_workflow_defs(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let defs = engine.list_workflow_defs().await?;
    Ok(HttpResponse::Ok().json(defs))
}

async fn get_workflow_def(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    query: web::Query<VersionQuery>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let name = path.into_inner();
    let def = engine.get_workflow_def(&name, query.version).await?;
    Ok(HttpResponse::Ok().json(def))
}

async fn delete_workflow_def(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, i32)>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let (name, version) = path.into_inner();
    engine.delete_workflow_def(&name, version).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn register_task_defs(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<super::OneOrMany<TaskDef>>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    check_task_defs(&body, "registerTaskDef")?;
    let mut result = Vec::new();
    for def in body.iter() {
        result.push(engine.register_task_def(def).await?);
    }
    Ok(HttpResponse::Ok().json(result))
}

async fn update_task_def(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<TaskDef>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    check_task_def(&body, "updateTaskDef")?;
    let def = engine.register_task_def(&body).await?;
    Ok(HttpResponse::Ok().json(def))
}

async fn list_task_defs(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let defs = engine.list_task_defs().await?;
    Ok(HttpResponse::Ok().json(defs))
}

async fn get_task_def(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let name = path.into_inner();
    let def = engine.get_task_def(&name).await?;
    Ok(HttpResponse::Ok().json(def))
}

async fn delete_task_def(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let name = path.into_inner();
    engine.delete_task_def(&name).await?;
    Ok(HttpResponse::Ok().finish())
}

#[derive(serde::Deserialize)]
struct VersionQuery {
    version: Option<i32>,
}

// ── Workflow Template Handlers ──

async fn register_template(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<WorkflowTemplate>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let tmpl = engine.register_template(&body).await?;
    Ok(HttpResponse::Ok().json(tmpl))
}

async fn list_templates(
    engine: web::Data<WorkflowEngine>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let templates = engine.list_templates().await?;
    Ok(HttpResponse::Ok().json(templates))
}

async fn get_template(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let tmpl = engine.get_template(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(tmpl))
}

async fn delete_template(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    engine.delete_template(&path.into_inner()).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn instantiate_template(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<InstantiateTemplateRequest>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    let wf_id = engine.instantiate_template(&body).await?;
    Ok(HttpResponse::Ok().json(wf_id))
}

// ── 109. Workflow Validation ───────────────────────────────────────────

async fn validate_workflow(
    engine: web::Data<WorkflowEngine>,
    body: web::Json<WorkflowDef>,
) -> Result<HttpResponse, crate::engine::EngineError> {
    check_workflow_def(&body, "validateWorkflowDef")?;
    let result = engine.validate_workflow_def(&body);
    Ok(HttpResponse::Ok().json(result))
}
