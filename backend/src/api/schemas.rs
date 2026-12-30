use actix_web::{HttpResponse, web};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::{EngineError, WorkflowEngine};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/schema")
            .route("", web::get().to(list))
            .route("", web::post().to(save))
            .route("/{name}", web::get().to(latest))
            .route("/{name}", web::delete().to(delete_all))
            .route("/{name}/{version}", web::get().to(get))
            .route("/{name}/{version}", web::delete().to(delete)),
    );
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    short: bool,
}

/// All schemas, or with `short` only their names and versions.
async fn list(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<ListQuery>,
) -> Result<HttpResponse, EngineError> {
    let mut schemas = engine.list_schemas().await?;
    if query.short {
        for schema in &mut schemas {
            *schema = json!({
                "name": schema["name"], "version": schema["version"], "createTime": 0, "updateTime": 0,
            });
        }
    }
    Ok(HttpResponse::Ok().json(schemas))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveQuery {
    #[serde(default)]
    new_version: bool,
}

async fn save(
    engine: web::Data<WorkflowEngine>,
    query: web::Query<SaveQuery>,
    body: web::Json<super::OneOrMany<Value>>,
) -> Result<HttpResponse, EngineError> {
    engine
        .save_schemas(body.into_inner().0, query.new_version)
        .await?;
    Ok(HttpResponse::Ok().finish())
}

async fn latest(
    engine: web::Data<WorkflowEngine>,
    name: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.get_schema(&name, None).await?))
}

async fn get(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, i32)>,
) -> Result<HttpResponse, EngineError> {
    Ok(HttpResponse::Ok().json(engine.get_schema(&path.0, Some(path.1)).await?))
}

async fn delete_all(
    engine: web::Data<WorkflowEngine>,
    name: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    engine.delete_schema(&name, None).await?;
    Ok(HttpResponse::Ok().finish())
}

async fn delete(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<(String, i32)>,
) -> Result<HttpResponse, EngineError> {
    engine.delete_schema(&path.0, Some(path.1)).await?;
    Ok(HttpResponse::Ok().finish())
}
