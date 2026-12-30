//! Large payloads that are uploaded on their own.

use actix_web::{HttpResponse, web};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::payloads::{MAX_PAYLOAD_BYTES, payload_path};
use crate::engine::{EngineError, WorkflowEngine};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::resource("/external/postgres/{path:.*}")
            .app_data(web::JsonConfig::default().limit(MAX_PAYLOAD_BYTES))
            .route(web::get().to(download))
            .route(web::put().to(upload)),
    );
}

#[derive(Deserialize)]
pub struct LocationQuery {
    #[serde(default)]
    path: String,
}

/// Where to upload a payload to, or download it from.
pub async fn storage_location(query: web::Query<LocationQuery>) -> HttpResponse {
    let path = payload_path(&query.path);
    HttpResponse::Ok()
        .json(json!({ "uri": format!("/api/external/postgres/{path}"), "path": path }))
}

async fn download(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
) -> Result<HttpResponse, EngineError> {
    let data = engine.find_payload(&path).await?;
    // Conductor answers with 200 for this too.
    Ok(HttpResponse::Ok().json(data.unwrap_or_else(|| {
        json!({ "Error": "Data with this ID does not exist or has been deleted from the external storage." })
    })))
}

async fn upload(
    engine: web::Data<WorkflowEngine>,
    path: web::Path<String>,
    body: web::Json<Value>,
) -> Result<HttpResponse, EngineError> {
    if path.trim().is_empty() {
        return Err(EngineError::InvalidInput("A payload needs a path".into()));
    }
    engine.save_payload(&path, &body).await?;
    Ok(HttpResponse::NoContent().finish())
}
